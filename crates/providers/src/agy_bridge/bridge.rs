use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, ModelEvent, OpenSession, OpenedBackend, ProviderError,
    RequestCapabilities, ThinkingLevel, TokenUsage,
};
use serde_json::Value;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::{BackendControl, BackendStream, BoxFuture, SessionBackendFactory};

use super::config::*;
use super::process::*;
use super::protocol::*;
use super::resident::*;
use super::resident_stream::{self, kill_and_remove_resident, run_resident_turn_attempt, Residents};
#[derive(Clone, Debug)]
pub(super) struct AgySessionState {
    #[allow(dead_code)]
    pub(super) session_id: String,
    pub(super) model_id: String,
    pub(super) thinking: ThinkingLevel,
    pub(super) workspace_root: String,
    pub(super) system_layers: Vec<String>,
    pub(super) conversation_id: Option<String>,
    pub(super) was_interrupted: bool,
    pub(super) last_active_tool: Option<String>,
    pub(super) pending_steer_text: Option<String>,
    pub(super) extra_allow_rules: Vec<String>,
}

#[derive(Clone)]
struct ActiveTurnControl {
    run_id: String,
    cancel_tx: mpsc::UnboundedSender<()>,
    cancel_started: Arc<std::sync::atomic::AtomicBool>,
    done: Arc<Notify>,
    finished: Arc<std::sync::atomic::AtomicBool>,
    retire_resident: Option<Arc<std::sync::atomic::AtomicBool>>,
    resident_cancel: Option<CancellationToken>,
}

struct ChannelBackendStream {
    rx: mpsc::UnboundedReceiver<Result<BackendEvent, ProviderError>>,
}

impl Stream for ChannelBackendStream {
    type Item = Result<BackendEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// AGY 官方 CLI 订阅桥接控制器 / Official `agy` CLI bridge controller.
#[derive(Clone)]
struct AgyLaunch {
    args: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    version: String,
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
pub struct AgyBridge {
    keepalive_launches: Arc<Mutex<HashMap<String, AgyLaunch>>>,
    config: AgyBridgeConfig,
    runner: Arc<dyn AgyCommandRunner>,
    usage_probe: Arc<crate::agy_usage::UsageProbe>,
    /// 按账号登录目录各有一个额度探针；`usage_probe` 是本机默认登录。
    /// One quota probe per account login directory; `usage_probe` is the default login.
    account_usage: Mutex<HashMap<PathBuf, Arc<crate::agy_usage::UsageProbe>>>,
    agy_version: Mutex<Option<String>>,
    mcp_checked: Mutex<bool>,
    concurrency: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<AgySessionState>>>>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveTurnControl>>>,
    resident_sessions: Residents,
    disabled_residents: Arc<Mutex<HashSet<String>>>,
    /// 仍在运行的子进程 PID（服务退出清理与 Job Object 兜底共用）。
    /// Live child process PIDs for shutdown cleanup and the Job Object fallback.
    live_pids: Arc<Mutex<HashSet<u32>>>,
}

impl AgyBridge {
    pub fn new(config: AgyBridgeConfig) -> Self {
        Self::with_runner(config, Arc::new(SystemAgyCommandRunner))
    }

    pub fn with_runner(config: AgyBridgeConfig, runner: Arc<dyn AgyCommandRunner>) -> Self {
        let permits = config.max_concurrent_turns.max(1);
        let usage_probe = crate::agy_usage::UsageProbe::new(
            resolve_agy_bin(config.agy_bin.as_deref()),
            Arc::clone(&runner),
            config.usage_timeout,
            config.usage_cache_ttl,
        );
        Self {
            config,
            runner,
            keepalive_launches: Default::default(),
            usage_probe,
            account_usage: Default::default(),
            agy_version: Mutex::new(None),
            mcp_checked: Mutex::new(false),
            concurrency: Arc::new(Semaphore::new(permits)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            resident_sessions: Arc::new(Mutex::new(HashMap::new())),
            disabled_residents: Arc::new(Mutex::new(HashSet::new())),
            live_pids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn config(&self) -> &AgyBridgeConfig {
        &self.config
    }

    /// 记录并返回 `agy --version` / Record and return `agy --version`.
    pub fn record_version(&self) -> Result<String, ProviderError> {
        {
            let guard = self.agy_version.lock().expect("agy_version");
            if let Some(v) = guard.as_ref() {
                return Ok(v.clone());
            }
        }
        let bin = resolve_agy_bin(self.config.agy_bin.as_deref());
        let ver = self.runner.version(&bin)?;
        *self.agy_version.lock().expect("agy_version") = Some(ver.clone());
        Ok(ver)
    }

    pub fn cached_version(&self) -> Option<String> {
        self.agy_version.lock().expect("agy_version").clone()
    }

    /// 兼容旧调用：未知会话存活状态时不清理。/ Legacy call: never clean without session-liveness evidence.
    pub fn cleanup_stale_agents(&self) -> std::io::Result<usize> {
        Ok(0)
    }

    /// 仅回收已证明属于本数据库且会话已不存在的 agent。/ Reclaim only agents owned by this database whose session is gone.
    pub fn cleanup_stale_agents_for_sessions(
        &self,
        sessions: &std::collections::BTreeSet<String>,
    ) -> std::io::Result<usize> {
        match (self.config.agents_dir.as_deref(), self.config.agent_owner.as_deref()) {
            (Some(dir), Some(owner)) => cleanup_owned_harness_agents(dir, owner, sessions),
            _ => Ok(0),
        }
    }

    /// 确保 `harness` MCP 服务器已全局注册（不动其他服务器）。
    pub fn ensure_mcp_registered(&self) -> Result<bool, ProviderError> {
        if !self.config.auto_register_mcp {
            return Ok(false);
        }
        {
            let checked = self.mcp_checked.lock().expect("mcp_checked");
            if *checked {
                return Ok(false);
            }
        }
        let (Some(cfg_path), Some(script_path)) =
            (self.config.mcp_config_path.as_deref(), self.config.mcp_server_script.as_deref())
        else {
            return Ok(false);
        };
        let bin = resolve_agy_bin(self.config.agy_bin.as_deref());
        let runner = Arc::clone(&self.runner);
        let added =
            ensure_harness_mcp_registered_with(cfg_path, script_path, |abs_script| runner.mcp_add(&bin, abs_script))?;
        *self.mcp_checked.lock().expect("mcp_checked") = true;
        Ok(added)
    }

    /// 查询 `agy usage --json` 并解析双桶配额。
    pub fn query_usage(&self) -> BoxFuture<Result<AgyQuotaSnapshot, ProviderError>> {
        self.query_usage_for(None)
    }

    /// 同上，但查指定账号（其登录目录）；`None` 为本机默认登录 / Same for the account logged in under `account_dir`; `None` is the default login.
    pub fn query_usage_for(&self, account_dir: Option<&Path>) -> BoxFuture<Result<AgyQuotaSnapshot, ProviderError>> {
        self.usage_probe_for(account_dir).query()
    }

    fn usage_probe_for(&self, account_dir: Option<&Path>) -> Arc<crate::agy_usage::UsageProbe> {
        let Some(dir) = account_dir else {
            return Arc::clone(&self.usage_probe);
        };
        let mut probes = self.account_usage.lock().expect("account_usage");
        Arc::clone(probes.entry(dir.to_owned()).or_insert_with(|| self.usage_probe.for_account(dir)))
    }

    /// 只读缓存并触发单个后台刷新，不等待 CLI / Read cache and trigger one background refresh without awaiting CLI.
    pub fn cached_usage(&self) -> crate::agy_usage::UsageSnapshot {
        self.cached_usage_for(None)
    }

    pub fn cached_usage_for(&self, account_dir: Option<&Path>) -> crate::agy_usage::UsageSnapshot {
        self.usage_probe_for(account_dir).snapshot()
    }

    /// 手动刷新：不等缓存到期就重新探测，同样立即返回 / Manual refresh: probe again without waiting for the cache to expire; returns at once as well.
    pub fn refresh_usage_for(&self, account_dir: Option<&Path>) -> crate::agy_usage::UsageSnapshot {
        self.usage_probe_for(account_dir).refresh()
    }

    /// 模型容量不能从 usage 猜测 / Do not infer model capacity from token usage.
    pub fn context_window(&self, model: &str) -> u64 {
        self.config
            .context_windows
            .get(model)
            .copied()
            .filter(|n| *n > 0)
            .unwrap_or_else(|| model_context_window(model))
    }

    /// 只读累计本地会话文件大小，不跟随链接 / Sum local conversation files read-only, without following links.
    pub fn session_data_bytes(&self, session_id: &str) -> u64 {
        let Some(id) = self.session_conversation_id(session_id) else {
            return 0;
        };
        if id.contains(['/', '\\']) || id == ".." {
            return 0;
        }
        self.config
            .brain_dir
            .as_ref()
            .map(|root| {
                let mut bytes = conversation_data_bytes(&root.join(&id));
                // AGY 1.5.9 的原生会话在 conversations/*.db，日志在 brain / Native sessions live in conversations/*.db; logs live in brain.
                if let Some(base) = root.parent() {
                    for suffix in [".db", ".db-wal", ".db-shm"] {
                        bytes = bytes.saturating_add(
                            std::fs::metadata(base.join("conversations").join(format!("{id}{suffix}")))
                                .map(|m| m.len())
                                .unwrap_or(0),
                        );
                    }
                }
                bytes
            })
            .unwrap_or(0)
    }

    pub fn session_conversation_id(&self, session_id: &str) -> Option<String> {
        let st = {
            let sessions = self.sessions.lock().expect("sessions");
            sessions.get(session_id).cloned()?
        };
        let conv_id = st.lock().expect("session_state").conversation_id.clone();
        conv_id
    }

    pub fn session_interrupted_info(&self, session_id: &str) -> (bool, Option<String>) {
        let sessions = self.sessions.lock().expect("sessions");
        let Some(st) = sessions.get(session_id) else {
            return (false, None);
        };
        let g = st.lock().expect("session_state");
        (g.was_interrupted, g.last_active_tool.clone())
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(std::sync::atomic::Ordering::Acquire))
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
    }

    /// 向活跃回合发送 Steer/Cancel 信号（首次尊重工具宽限期，二次立即强杀）。
    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        let ctrl = self.active_turns.lock().expect("active_turns").get(session_id).cloned();
        if let Some(c) = ctrl {
            let _ = c.cancel_tx.send(());
            true
        } else {
            false
        }
    }

    /// Signal a resident step without waiting for a session settings/actor RPC.
    /// This is the same token the actor will cancel, so the two paths do not
    /// accidentally count as a second (force-kill) stop.
    pub fn cancel_resident_run_now(&self, session_id: &str, run_id: &str) -> bool {
        self.cancel_resident_run_now_with(session_id, run_id, || {})
    }

    /// Run a first-stop fence before the matching resident can finish and release queued work.
    pub fn cancel_resident_run_now_with(&self, session_id: &str, run_id: &str, before_cancel: impl FnOnce()) -> bool {
        let turns = self.active_turns.lock().expect("active_turns");
        let token = turns
            .get(session_id)
            .filter(|turn| turn.run_id == run_id && !turn.finished.load(std::sync::atomic::Ordering::Acquire))
            .and_then(|turn| turn.resident_cancel.as_ref());
        if let Some(token) = token {
            if !token.is_cancelled() {
                before_cancel();
            }
            token.cancel();
        }
        token.is_some()
    }

    /// Atomically bind cancellation to the expected run, never a replacement turn.
    pub fn signal_run_cancel(&self, session_id: &str, expected_run_id: &str) -> bool {
        let tx = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| c.run_id == expected_run_id && !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.cancel_tx.clone());
        if let Some(tx) = tx {
            tx.send(()).is_ok()
        } else {
            false
        }
    }

    /// 当前活跃回合的 run_id（无活跃回合时返回 None）。
    /// Run id of the currently active turn for this session, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.run_id.clone())
    }

    /// 仍在运行的 AGY 子进程 PID 快照 / Snapshot of live child PIDs.
    pub fn live_child_pids(&self) -> Vec<u32> {
        self.live_pids.lock().expect("live_pids").iter().copied().collect()
    }

    /// 重启后按会话恢复后端 conversation 引用（服务端从持久化存储读回）。
    /// 返回 true 表示恢复值已生效；false 表示内存中已有另一个存活 conversation（内存优先）。
    /// Restore a persisted conversation ref after a restart; false means a different live ref won.
    pub fn restore_conversation(&self, session_id: &str, conversation_id: &str) -> bool {
        let conv = conversation_id.trim();
        if conv.is_empty() {
            return false;
        }
        let state = {
            let mut map = self.sessions.lock().expect("sessions");
            map.entry(session_id.to_owned())
                .or_insert_with(|| {
                    Arc::new(Mutex::new(AgySessionState {
                        session_id: session_id.to_owned(),
                        model_id: String::new(),
                        thinking: ThinkingLevel::Medium,
                        workspace_root: String::new(),
                        system_layers: Vec::new(),
                        conversation_id: None,
                        was_interrupted: false,
                        last_active_tool: None,
                        pending_steer_text: None,
                        extra_allow_rules: Vec::new(),
                    }))
                })
                .clone()
        };
        let mut g = state.lock().expect("session_state");
        match g.conversation_id.as_deref() {
            Some(existing) if existing != conv => false,
            Some(_) => true,
            None => {
                g.conversation_id = Some(conv.to_owned());
                true
            }
        }
    }

    /// 服务退出时关闭全部 AGY 回合与子进程：先取消，等待（有超时），再强杀残留进程树。
    /// Close every AGY turn and child process on service exit, bounded by `timeout`.
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        self.usage_probe.shutdown().await;
        let account_usage: Vec<_> = self.account_usage.lock().expect("account_usage").values().cloned().collect();
        for probe in account_usage {
            probe.shutdown().await;
        }
        let ctrls: Vec<ActiveTurnControl> = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.values().cloned().collect()
        };
        // 连发两次取消：第二次绕过工具宽限期立即强杀。
        for c in &ctrls {
            c.cancel_started.store(true, std::sync::atomic::Ordering::Release);
            let _ = c.cancel_tx.send(());
            let _ = c.cancel_tx.send(());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline
            && ctrls.iter().any(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resident_sids: Vec<String> =
            self.resident_sessions.lock().expect("resident_sessions").keys().cloned().collect();
        let mut killed_residents = 0usize;
        for sid in &resident_sids {
            if self.close_resident_session(sid) {
                killed_residents += 1;
            }
        }
        let remaining = self.live_child_pids();
        let kill: KillTree = Arc::new(kill_process_tree);
        for pid in &remaining {
            kill_off_worker(&kill, *pid).await;
        }
        let sids: Vec<String> = self.sessions.lock().expect("sessions").keys().cloned().collect();
        for sid in &sids {
            self.close_session(sid);
        }
        remaining.len() + killed_residents
    }

    /// 该会话当前是否持有存活的后台常驻交互进程。
    pub fn has_resident_process(&self, session_id: &str) -> bool {
        self.resident_sessions.lock().expect("resident_sessions").contains_key(session_id)
    }

    /// 仅关闭指定会话的常驻交互进程（保留会话记忆与 `conversation_id`，供切回 `-p` 模式使用）。
    pub fn close_resident_session(&self, session_id: &str) -> bool {
        kill_and_remove_resident(&self.resident_sessions, session_id)
    }

    /// Replace an idle resident with a shared prewarm slot after model commit.
    pub fn prewarm_resident_model(&self, session_id: &str, model: &str) {
        let turns = self.active_turns.lock().expect("active_turns");
        if turns.contains_key(session_id) {
            return;
        }
        resident_stream::prewarm_model(&self.config, &self.runner, &self.resident_sessions, session_id, model);
    }

    /// Apply the committed setting and retire the current resident without cancelling its turn.
    pub fn set_resident_enabled(&self, session_id: &str, enabled: bool) {
        let turns = self.active_turns.lock().expect("active_turns");
        let mut disabled = self.disabled_residents.lock().expect("disabled_residents");
        if enabled {
            disabled.remove(session_id);
            return;
        }
        disabled.insert(session_id.to_owned());
        if let Some(retire) = turns.get(session_id).and_then(|turn| turn.retire_resident.as_ref()) {
            retire.store(true, std::sync::atomic::Ordering::Release);
        } else {
            self.close_resident_session(session_id);
        }
    }

    /// 关闭或换窗时删除专用 `agent.md` 目录并清理内存状态与常驻进程。
    pub fn close_session(&self, session_id: &str) {
        self.signal_session_cancel(session_id);
        self.close_resident_session(session_id);
        self.disabled_residents.lock().expect("disabled_residents").remove(session_id);
        self.sessions.lock().expect("sessions").remove(session_id);
        self.keepalive_launches.lock().expect("keepalive launches").remove(session_id);
        if let Some(dir) = self.config.agents_dir.as_deref() {
            let _ = remove_session_agent(dir, session_id);
        }
    }

    fn ensure_session_state(
        &self,
        session_id: &str,
        model_id: &str,
        workspace_root: &str,
        system_layers: &[String],
    ) -> Arc<Mutex<AgySessionState>> {
        let mut map = self.sessions.lock().expect("sessions");
        let entry = map
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(AgySessionState {
                    session_id: session_id.to_owned(),
                    model_id: model_id.to_owned(),
                    thinking: ThinkingLevel::Medium,
                    workspace_root: workspace_root.to_owned(),
                    system_layers: system_layers.to_vec(),
                    conversation_id: None,
                    was_interrupted: false,
                    last_active_tool: None,
                    pending_steer_text: None,
                    extra_allow_rules: Vec::new(),
                }))
            })
            .clone();
        {
            let mut g = entry.lock().expect("session_state");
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

    /// 启动单个 AGY 回合（默认关闭常驻模式，走单次 `-p` 路径）。
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            AgyTurnOptions { mcp_env, resident: false },
            cancel,
        )
    }

    /// 启动单个 AGY 回合（支持 `AgyTurnOptions::resident` 后台常驻交互模式及异常自动回退 `-p` 模式）。
    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            options,
            cancel,
            false,
        )
    }

    /// Run a direct subagent turn with explicitly scoped per-step and turn-total usage.
    pub fn run_subagent_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            AgyTurnOptions { mcp_env, resident: false },
            cancel,
            true,
        )
    }

    fn run_turn_inner(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
        scoped_usage: bool,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let AgyTurnOptions { mcp_env, resident } = options;
        let session_id = session_id.into();
        let run_id = run_id.into();
        let model_id = model_id.into();
        let workspace_root = workspace_root.into();
        let user_prompt = user_prompt.into();
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let concurrency = Arc::clone(&self.concurrency);
        let active_turns = Arc::clone(&self.active_turns);
        let resident_sessions = Arc::clone(&self.resident_sessions);
        let disabled_residents = Arc::clone(&self.disabled_residents);
        let live_pids = Arc::clone(&self.live_pids);
        let keepalive_launches = Arc::clone(&self.keepalive_launches);
        let usage_probe = Arc::clone(&self.usage_probe);

        let agy_version = self.cached_version();
        let mcp_checked = *self.mcp_checked.lock().expect("mcp_checked");
        let session_state = self.ensure_session_state(&session_id, &model_id, &workspace_root, &system_layers);

        Box::pin(async move {
            let setup_runner = Arc::clone(&runner);
            let setup_config = config.clone();
            let setup = tokio::task::spawn_blocking(move || {
                let bin = resolve_agy_bin(setup_config.agy_bin.as_deref());
                let version = agy_version.map(Ok).unwrap_or_else(|| setup_runner.version(&bin))?;
                if setup_config.auto_register_mcp && !mcp_checked {
                    if let (Some(cfg), Some(script)) =
                        (setup_config.mcp_config_path.as_deref(), setup_config.mcp_server_script.as_deref())
                    {
                        ensure_harness_mcp_registered_with(cfg, script, |abs| setup_runner.mcp_add(&bin, abs))?;
                    }
                }
                Ok::<_, ProviderError>(version)
            });
            let agy_version = tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,setup)=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: initialization deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|e|ProviderError::Transport{message:e.to_string(),retryable:true})??,
            };
            if model_id.trim().is_empty() {
                return Err(ProviderError::Protocol { message: "agy-bridge requires explicit model_id".to_owned() });
            }

            let prev_turn = { active_turns.lock().expect("active_turns").get(&session_id).cloned() };
            if let Some(prev) = prev_turn {
                let notified = prev.done.notified();
                tokio::pin!(notified);
                // Register waiter BEFORE checking `finished` to avoid tokio::sync::Notify lost wakeup.
                notified.as_mut().enable();
                if !prev.finished.load(std::sync::atomic::Ordering::Acquire) {
                    if !prev.cancel_started.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        let _ = prev.cancel_tx.send(());
                    }
                    if !prev.finished.load(std::sync::atomic::Ordering::Acquire) {
                        tokio::select! {
                            _ = notified => {}
                            _ = tokio::time::sleep(config.tool_grace_period + Duration::from_secs(2)) => {}
                        }
                    }
                }
            }

            let permit = tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,concurrency.acquire_owned())=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: concurrency wait deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|_|ProviderError::Protocol{message:"agy concurrency semaphore closed".into()})?,
            };

            let agent_name = agent_name_for_session(&session_id);
            let default_tools;
            let tools = if let Some(mcp) = &mcp_env {
                mcp.tool_definitions.as_ref()
            } else {
                default_tools = default_harness_tools();
                &default_tools
            };
            if let Some(agents_dir) = config.agents_dir.as_deref() {
                let md = build_agent_markdown_with_tools(&agent_name, &system_layers, &workspace_root, tools);
                write_owned_session_agent(agents_dir, &session_id, &md, config.agent_owner.as_deref())?;
            }

            let (conv_id, effective_prompt, allow_rules) = {
                let mut g = session_state.lock().expect("session_state");
                let steer = g.pending_steer_text.take().filter(|s| !s.trim().is_empty());
                let combined_prompt = match steer {
                    Some(steer_txt) if !user_prompt.contains(&steer_txt) => {
                        if user_prompt.trim().is_empty() {
                            steer_txt
                        } else {
                            format!("[Steer]: {steer_txt}\n\n{user_prompt}")
                        }
                    }
                    _ => user_prompt.clone(),
                };
                let prompt = if g.was_interrupted {
                    g.was_interrupted = false;
                    let tool = g.last_active_tool.take();
                    format_interrupted_resume_prefix(tool.as_deref(), &combined_prompt)
                } else {
                    combined_prompt
                };
                let mut rules = config.extra_allow_rules.clone();
                for r in &g.extra_allow_rules {
                    if !rules.contains(r) {
                        rules.push(r.clone());
                    }
                }
                (g.conversation_id.clone(), prompt, rules)
            };
            let settings_json = build_turn_settings_with_tools(tools, &allow_rules);
            let stdin_payload = encode_stdin_user_message(&effective_prompt);

            let mut env_vars = Vec::from_iter(without_browser());
            let turn_tool_cancel = CancellationToken::new();
            if let Some(ref mcp) = mcp_env {
                env_vars.push(("HARNESS_MCP_ENDPOINT".to_owned(), mcp.endpoint.clone()));
                env_vars.push(("HARNESS_MCP_TOKEN".to_owned(), mcp.token.clone()));
                if let Some(id) = &mcp.catalog_id {
                    env_vars.push(("HARNESS_MCP_CATALOG".to_owned(), id.clone()));
                }

                if let Some(ref cb) = mcp.on_turn_tool_cancel {
                    cb(turn_tool_cancel.clone());
                }
            }

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let retire_resident = {
                let mut turns = active_turns.lock().expect("active_turns");
                let enabled = resident && !disabled_residents.lock().expect("disabled_residents").contains(&session_id);
                let retire = enabled.then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
                turns.insert(
                    session_id.clone(),
                    ActiveTurnControl {
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        resident_cancel: retire.as_ref().map(|_| cancel.clone()),
                        retire_resident: retire.clone(),
                    },
                );
                retire
            };

            let bin = resolve_agy_bin(config.agy_bin.as_deref());
            let cwd = PathBuf::from(&workspace_root);

            tokio::spawn(async move {
                let _permit = permit;
                let mut attempt = 0usize;
                let mut current_conv = conv_id;
                let mut turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                let activity = mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();
                let idle_timeout = config.turn_timeout.min(config.idle_timeout);

                let mut run_print_loop = true;
                if retire_resident.is_some() {
                    if let Ok(baseline_args) =
                        build_turn_argv(&model_id, &agent_name, current_conv.as_deref(), &settings_json)
                    {
                        keepalive_launches.lock().expect("keepalive launches").insert(
                            session_id.clone(),
                            AgyLaunch {
                                args: baseline_args,
                                cwd: cwd.clone(),
                                env: env_vars.clone(),
                                version: agy_version.clone(),
                            },
                        );
                    }
                    let outcome = run_resident_turn_attempt(
                        &config,
                        &runner,
                        &resident_sessions,
                        &session_state,
                        &session_id,
                        &model_id,
                        &agent_name,
                        &agy_version,
                        &cwd,
                        &settings_json,
                        &env_vars,
                        &mcp_env,
                        &effective_prompt,
                        current_conv.clone(),
                        &turn_tool_cancel,
                        &cancel,
                        &mut cancel_rx,
                        &cancel_started_flag,
                        retire_resident.as_deref().expect("resident control"),
                        &ev_tx,
                    )
                    .await;
                    match outcome {
                        ResidentTurnOutcome::Completed | ResidentTurnOutcome::Cancelled => {
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::RateLimited { message, conv_id: rl_conv, had_side_effects, last_tool } => {
                            emit_resident_rate_limited(
                                &model_id,
                                message,
                                rl_conv,
                                had_side_effects,
                                last_tool,
                                &usage_probe,
                                &session_state,
                                &ev_tx,
                            )
                            .await;
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::FallbackToPrint(reason) => {
                            warn_resident_fallback(&reason, &session_id, &ev_tx);
                            turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                        }
                        ResidentTurnOutcome::FailedAfterDispatch(reason) => {
                            let _ = ev_tx.send(Err(ProviderError::Transport {
                                message: format!(
                                    "AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{reason}）"
                                ),
                                retryable: false,
                            }));
                            run_print_loop = false;
                        }
                    }
                } else {
                    kill_and_remove_resident(&resident_sessions, &session_id);
                }

                #[allow(clippy::while_immutable_condition)] // a guard; the body leaves with break
                while run_print_loop {
                    let args = match build_turn_argv(&model_id, &agent_name, current_conv.as_deref(), &settings_json) {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ev_tx.send(Err(e));
                            break;
                        }
                    };

                    keepalive_launches.lock().expect("keepalive launches").insert(
                        session_id.clone(),
                        AgyLaunch {
                            args: args.clone(),
                            cwd: cwd.clone(),
                            env: env_vars.clone(),
                            version: agy_version.clone(),
                        },
                    );
                    let mut parser =
                        AgyStreamParser::new(model_id.clone(), agy_version.clone(), config.brain_dir.clone());
                    parser.conversation_id = current_conv.clone();
                    parser.scoped_usage = scoped_usage;
                    parser.defer_sync_thinking_poll = true;
                    // Resumed transcripts contain earlier turns: never replay their thinking as new output.
                    let _ = parser.poll_thinking_async().await;
                    let host_generation = activity.generation();
                    let (spawn_tx, spawn_rx) = tokio::sync::oneshot::channel();
                    let spawn_runner = Arc::clone(&runner);
                    let spawn_bin = bin.clone();
                    let spawn_cwd = cwd.clone();
                    let spawn_payload = stdin_payload.clone();
                    let spawn_env = env_vars.clone();
                    tokio::task::spawn_blocking(move || {
                        let result = spawn_runner.spawn_turn(&spawn_bin, &args, &spawn_cwd, &spawn_payload, &spawn_env);
                        // A late child must not outlive the timed-out request that owned it.
                        if let Err(Ok(child)) = spawn_tx.send(result) {
                            (child.kill_fn)(child.pid);
                        }
                    });
                    let spawned = tokio::select! {
                        _=cancel.cancelled()=>{let _=ev_tx.send(Err(ProviderError::Cancelled));break;},
                        result=tokio::time::timeout(config.startup_timeout,spawn_rx)=>match result {
                            Ok(Ok(Ok(child)))=>child,
                            Ok(Ok(Err(error)))=>{let _=ev_tx.send(Err(error));break;},
                            _=>{let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: spawn deadline exceeded，可重试".into(),retryable:true}));break;},
                        }
                    };

                    let SpawnedAgyTurn { pid, mut stdout_lines, stderr_handle, wait_handle, kill_fn } = spawned;
                    let kill_fn: KillTree = kill_fn.into();

                    live_pids.lock().expect("live_pids").insert(pid);

                    let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
                    std::thread::spawn(move || {
                        let code = wait_handle.join().ok().flatten();
                        let stderr = stderr_handle.join().unwrap_or_default();
                        let _ = exit_tx.send((code, stderr));
                    });

                    let mut we_killed = false;
                    let mut grace_deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
                    let mut cancel_signal_count = 0usize;
                    let mut exit_info: Option<(Option<i32>, String)> = None;
                    let mut pending_rate_limit: Option<String> = None;
                    let mut stdout_closed = false;
                    let mut idle_deadline = tokio::time::Instant::now() + config.idle_timeout;
                    let mut timed_out = false;
                    let mut reap_deadline = None;
                    let mut thinking_poll = tokio::time::interval(Duration::from_millis(250));
                    let mut thinking_poll_task: Option<
                        tokio::task::JoinHandle<(
                            IncrementalTranscriptReader,
                            HashSet<u64>,
                            Vec<Result<BackendEvent, ProviderError>>,
                        )>,
                    > = None;
                    loop {
                        tokio::select! {
                            _=thinking_poll.tick(), if !timed_out && thinking_poll_task.is_none() => {
                                thinking_poll_task = parser.spawn_thinking_poll();
                            }
                            polled = async {
                                thinking_poll_task.as_mut().expect("checked by guard").await
                            }, if thinking_poll_task.is_some() => {
                                thinking_poll_task = None;
                                match polled {
                                    Ok((reader, seen, items)) => {
                                        parser.restore_thinking_poll(reader, seen);
                                        for item in items { let _ = ev_tx.send(item); }
                                    }
                                    Err(_) => {
                                        parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                                    }
                                }
                            }
                            _ = activity.idle_until(turn_deadline.min(idle_deadline), idle_timeout),
                                if !timed_out && !we_killed && cancel_signal_count == 0 => {
                                timed_out=true;we_killed=true;turn_tool_cancel.cancel();kill_off_worker(&kill_fn,pid).await;
                                reap_deadline=Some(tokio::time::Instant::now()+Duration::from_secs(2));
                                let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: no output or turn deadline exceeded，回合失败，可重试".into(),retryable:true}));
                            }
                            _=async {if let Some(deadline)=reap_deadline {tokio::time::sleep_until(deadline).await;}}, if reap_deadline.is_some()=>break,
                            maybe_line = stdout_lines.recv(), if !stdout_closed => {
                                match maybe_line {
                                    Some(line) => {
                                        // Only child output is activity, not the local thinking poll.
                                        if !timed_out && !we_killed && cancel_signal_count == 0 {
                                            let activity = tokio::time::Instant::now();
                                            turn_deadline = activity + config.turn_timeout;
                                            idle_deadline = activity + config.idle_timeout;
                                        }
                                        let was_tool_active = parser.active_tool.is_some();
                                        let events = parser.feed_line(&line);
                                        if let Some(ref cid) = parser.conversation_id {
                                            current_conv = Some(cid.clone());
                                            session_state.lock().expect("session_state").conversation_id = Some(cid.clone());
                                        }
                                        if grace_deadline.is_some() && was_tool_active && parser.active_tool.is_none() && !we_killed {
                                            we_killed = true;
                                            turn_tool_cancel.cancel();
                                            if let Some(ref mcp) = mcp_env {
                                                if let Some(ref tc) = mcp.tool_cancel {
                                                    tc.cancel();
                                                }
                                            }
                                            kill_off_worker(&kill_fn, pid).await;
                                            reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                        }
                                        if parser.emitted_finished {
                                            if let Some(handle) = thinking_poll_task.take() {
                                                if let Ok((reader, seen, items)) = handle.await {
                                                    parser.restore_thinking_poll(reader, seen);
                                                    for item in items { let _ = ev_tx.send(item); }
                                                } else {
                                                    parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                                                }
                                            }
                                            let final_thinking = parser.poll_thinking_async().await;
                                            pending_rate_limit = None;
                                            parser.rate_limited_message = None;
                                            let mut final_thinking = Some(final_thinking);
                                            for item in events {
                                                if matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. }))) {
                                                    if let Some(items) = final_thinking.take() {
                                                        for t in items { let _ = ev_tx.send(t); }
                                                    }
                                                }
                                                let _ = ev_tx.send(item);
                                            }
                                            if let Some(items) = final_thinking.take() {
                                                for t in items { let _ = ev_tx.send(t); }
                                            }
                                        } else if let Some(rl) = parser.rate_limited_message.take() {
                                            pending_rate_limit = Some(rl);
                                        } else {
                                            for item in events {
                                                let _ = ev_tx.send(item);
                                            }
                                        }
                                    }
                                    None => {
                                        stdout_closed = true;
                                        if exit_info.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            res = &mut exit_rx, if exit_info.is_none() => {
                                exit_info = Some(res.unwrap_or((None, String::new())));
                                if stdout_closed {
                                    break;
                                }
                            }
                            _ = cancel.cancelled(), if cancel_signal_count == 0 => {
                                cancel_signal_count = 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            Some(()) = cancel_rx.recv() => {
                                cancel_signal_count += 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if cancel_signal_count >= 2 || parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else if grace_deadline.is_none() {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            _ = async {
                                if let Some(ref mut g) = grace_deadline {
                                    g.as_mut().await;
                                }
                            }, if grace_deadline.is_some() => {
                                grace_deadline = None;
                                if !we_killed {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                }
                            }
                        }
                    }

                    if let Some(handle) = thinking_poll_task.take() {
                        if let Ok((reader, seen, items)) = handle.await {
                            parser.restore_thinking_poll(reader, seen);
                            for item in items {
                                let _ = ev_tx.send(item);
                            }
                        } else {
                            parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                        }
                    }
                    if timed_out {
                        live_pids.lock().expect("live_pids").remove(&pid);
                        break;
                    }
                    while let Ok(line) = stdout_lines.try_recv() {
                        let events = parser.feed_line(&line);
                        if let Some(ref cid) = parser.conversation_id {
                            current_conv = Some(cid.clone());
                            session_state.lock().expect("session_state").conversation_id = Some(cid.clone());
                        }
                        if parser.emitted_finished {
                            let final_thinking = parser.poll_thinking_async().await;
                            pending_rate_limit = None;
                            parser.rate_limited_message = None;
                            let mut final_thinking = Some(final_thinking);
                            for item in events {
                                if matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. }))) {
                                    if let Some(items) = final_thinking.take() {
                                        for t in items {
                                            let _ = ev_tx.send(t);
                                        }
                                    }
                                }
                                let _ = ev_tx.send(item);
                            }
                            if let Some(items) = final_thinking.take() {
                                for t in items {
                                    let _ = ev_tx.send(t);
                                }
                            }
                        } else if let Some(rl) = parser.rate_limited_message.take() {
                            pending_rate_limit = Some(rl);
                        } else {
                            for item in events {
                                let _ = ev_tx.send(item);
                            }
                        }
                    }

                    live_pids.lock().expect("live_pids").remove(&pid);
                    let (exit_code, stderr) = exit_info.unwrap_or((None, String::new()));
                    if we_killed && !parser.saw_result {
                        let mut g = session_state.lock().expect("session_state");
                        g.was_interrupted = true;
                        g.last_active_tool = parser.active_tool.clone().or(parser.last_active_tool.clone());
                    }

                    let tail_events = parser.finish_on_exit(exit_code, we_killed, &stderr);
                    if parser.emitted_finished {
                        pending_rate_limit = None;
                        parser.rate_limited_message = None;
                    } else if let Some(rl) = parser.rate_limited_message.take() {
                        pending_rate_limit = Some(rl);
                    }

                    if let Some(rl_msg) = (!parser.emitted_finished).then_some(pending_rate_limit).flatten() {
                        let bucket_id = bucket_for_model(&model_id);
                        let snap = usage_probe.query().await.ok();

                        let (exhausted, reset_time) = match &snap {
                            Some(s) => {
                                let b = s.bucket_for_model(&model_id);
                                (b.is_exhausted(), b.earliest_reset_time().map(str::to_owned))
                            }
                            None => (false, None),
                        };

                        // 本回合已有工具步骤进入 ACTIVE/DONE，说明副作用已经发生：
                        // 原样重放 stdin_payload 会再次提交原始任务并重复执行非幂等命令。
                        // 此时不自动重试，改为标记 Interrupted，由下一回合的续接前缀恢复。
                        // Side effects already happened, so never replay the same payload;
                        // mark the turn interrupted and let the resume prefix continue it.
                        let had_side_effects = parser.had_tool_step || activity.generation() != host_generation;
                        if !exhausted
                            && !had_side_effects
                            && attempt < config.rate_limit_max_retries
                            && !we_killed
                            && !cancel.is_cancelled()
                        {
                            let shift = attempt.min(6) as u32;
                            let delay = config.rate_limit_initial_backoff.saturating_mul(1 << shift);
                            attempt += 1;
                            tokio::select! {
                                _ = tokio::time::sleep(delay) => continue,
                                _ = cancel.cancelled() => {
                                    if let Some(usage) = parser.rate_limited_summary.take() {
                                        let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                                    }
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                    break;
                                }
                            }
                        }

                        let continuation_hint = if had_side_effects && !we_killed {
                            let mut g = session_state.lock().expect("session_state");
                            g.was_interrupted = true;
                            g.last_active_tool = parser.last_active_tool.clone().or(parser.active_tool.clone());
                            let tool = g.last_active_tool.clone().unwrap_or_else(|| "无".to_owned());
                            format!(
                                "；本回合已执行工具步骤（最后活跃工具 {tool}），未自动重放原任务，下一回合将按「上一回合被中断」续接"
                            )
                        } else {
                            String::new()
                        };

                        if let Some(usage) = parser.rate_limited_summary.take() {
                            let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                        }
                        let _ = ev_tx.send(Err(ProviderError::RateLimited {
                            message: format!(
                                "RESOURCE_EXHAUSTED for {} (reset_time={:?}): {}{continuation_hint}",
                                bucket_id.as_str(),
                                reset_time,
                                rl_msg
                            ),
                            retry_after_ms: None,
                        }));
                        break;
                    }

                    for item in tail_events {
                        let _ = ev_tx.send(item);
                    }
                    break;
                }

                let mut turns = active_turns.lock().expect("active_turns");
                if turns.get(&session_id).is_some_and(|c| c.run_id == run_id) {
                    if retire_resident.as_ref().is_some_and(|retire| retire.load(std::sync::atomic::Ordering::Acquire))
                    {
                        kill_and_remove_resident(&resident_sessions, &session_id);
                    }
                    turns.remove(&session_id);
                }
                finished_flag.store(true, std::sync::atomic::Ordering::Release);
                done_notify.notify_waiters();
            });

            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}

impl SessionBackendFactory for AgyBridge {
    fn open(&self, spec: OpenSession) -> BoxFuture<Result<OpenedBackend, ProviderError>> {
        let sid = spec.session_id.as_str().to_owned();
        let ver_res = self.record_version();
        let reg_res = self.ensure_mcp_registered();
        let state = self.ensure_session_state(&sid, &spec.model_id, &spec.workspace_root, &spec.system_layers);
        {
            let mut g = state.lock().expect("session_state");
            g.thinking = spec.thinking;
            if let Some(ref cp) = spec.resume_checkpoint_ref {
                g.conversation_id = Some(cp.clone());
            }
        }
        let agent_write_res = self.config.agents_dir.as_deref().map(|dir| {
            let md = build_agent_markdown(&agent_name_for_session(&sid), &spec.system_layers, &spec.workspace_root);
            write_owned_session_agent(dir, &sid, &md, self.config.agent_owner.as_deref())
        });

        Box::pin(async move {
            let _ = ver_res?;
            let _ = reg_res?;
            if let Some(res) = agent_write_res {
                res?;
            }
            Ok(OpenedBackend {
                session_id: spec.session_id,
                provider_id: spec.provider_id,
                capabilities: RequestCapabilities::agy_cli(),
                backend_session_ref: spec.resume_checkpoint_ref,
            })
        })
    }
}

impl BackendControl for AgyBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        match cmd {
            BackendCommand::CancelStep { run_id, .. } => {
                let matched_sid = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched_sid {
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
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched_sid {
                    let trimmed = text.trim();
                    let has_steer_text = !trimmed.is_empty();
                    if has_steer_text {
                        if let Some(state) = self.sessions.lock().expect("sessions").get(&sid).cloned() {
                            let mut g = state.lock().expect("session_state");
                            match &mut g.pending_steer_text {
                                Some(existing) => {
                                    existing.push_str("\n\n");
                                    existing.push_str(trimmed);
                                }
                                slot @ None => *slot = Some(trimmed.to_owned()),
                            }
                        }
                    }
                    let _ = tx.send(());
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: true,
                            ack_ref: Some(sid),
                            detail: Some(if has_steer_text {
                                "steer interrupt signaled; steer text queued for next turn".to_owned()
                            } else {
                                "steer interrupt signaled".to_owned()
                            }),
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
            BackendCommand::RewindTo { .. } => {
                Box::pin(
                    async move { Err(ProviderError::CapabilityUnsupported { capability: "rewind_to".to_owned() }) },
                )
            }
            BackendCommand::UpdateThinking { thinking } => {
                let sessions = self.sessions.lock().expect("sessions");
                for st in sessions.values() {
                    st.lock().expect("session_state").thinking = thinking;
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
