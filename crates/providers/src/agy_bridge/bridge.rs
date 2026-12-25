mod control;
mod keepalive;
mod turn;
mod usage;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use harness_types::ProviderError;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use super::resident_stream::{kill_and_remove_resident, Residents};
use super::{
    cleanup_owned_harness_agents, conversation_data_bytes, kill_off_worker, model_context_window, remove_session_agent,
    resident_stream, resolve_agy_bin, KillTree, SystemAgyCommandRunner,
};
use crate::{AgyBridgeConfig, AgyCommandRunner};
use keepalive::AgyLaunch;

#[derive(Clone, Debug)]
pub(super) struct AgySessionState {
    pub(super) model_id: String,
    pub(super) workspace_root: String,
    pub(super) system_layers: Vec<String>,
    pub(super) conversation_id: Option<String>,
    pub(super) was_interrupted: bool,
    pub(super) last_active_tool: Option<String>,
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

/// What `agy --version` said, and for which state of the program file. Asking starts a process.
#[derive(Default)]
struct KnownVersion(Mutex<Option<(Option<SystemTime>, String)>>);

impl KnownVersion {
    /// Asks once, and again after an update has replaced the file. A bare program name has no file to look at.
    fn of(&self, bin: &Path, ask: impl FnOnce() -> Result<String, ProviderError>) -> Result<String, ProviderError> {
        let written = std::fs::metadata(bin).and_then(|file| file.modified()).ok();
        let mut known = self.0.lock().expect("agy version");
        if let Some((_, version)) = known.as_ref().filter(|(at, _)| *at == written) {
            return Ok(version.clone());
        }
        let version = ask()?;
        *known = Some((written, version.clone()));
        Ok(version)
    }
}

/// Runs turns on the official `agy` command line client.
pub struct AgyBridge {
    keepalive_launches: Arc<Mutex<HashMap<String, AgyLaunch>>>,
    config: AgyBridgeConfig,
    runner: Arc<dyn AgyCommandRunner>,
    usage_probe: Arc<crate::agy_usage::UsageProbe>,
    /// One quota probe per account login directory; `usage_probe` is the default login of this machine.
    /// One quota probe per account login directory; `usage_probe` is the default login.
    account_usage: Mutex<HashMap<PathBuf, Arc<crate::agy_usage::UsageProbe>>>,
    version: Arc<KnownVersion>,
    concurrency: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<AgySessionState>>>>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveTurnControl>>>,
    resident_sessions: Residents,
    disabled_residents: Arc<Mutex<HashSet<String>>>,
    /// PIDs of the children still running, for the cleanup at shutdown and for the job object.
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
            version: Arc::default(),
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

    /// Reclaims only agents that this database owns and whose session is gone.
    pub fn cleanup_stale_agents_for_sessions(
        &self,
        sessions: &std::collections::BTreeSet<String>,
    ) -> std::io::Result<usize> {
        match (self.config.agents_dir.as_deref(), self.config.agent_owner.as_deref()) {
            (Some(dir), Some(owner)) => cleanup_owned_harness_agents(dir, owner, sessions),
            _ => Ok(0),
        }
    }

    /// Do not infer model capacity from token usage.
    pub fn context_window(&self, model: &str) -> u64 {
        self.config
            .context_windows
            .get(model)
            .copied()
            .filter(|n| *n > 0)
            .unwrap_or_else(|| model_context_window(model))
    }

    /// Sum local conversation files read-only, without following links.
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
                // Native sessions live in conversations/*.db; logs live in brain.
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

    /// Snapshot of live child PIDs.
    pub fn live_child_pids(&self) -> Vec<u32> {
        self.live_pids.lock().expect("live_pids").iter().copied().collect()
    }

    /// After a restart: takes the conversation that the server stored for this session.
    /// False if a live conversation is already in memory, which wins.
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
                        model_id: String::new(),
                        workspace_root: String::new(),
                        system_layers: Vec::new(),
                        conversation_id: None,
                        was_interrupted: false,
                        last_active_tool: None,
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

    /// On shutdown: cancels all turns, waits a bounded time, then kills what is left of the process trees.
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
        // The second cancel skips the grace period of a running tool.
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
        let kill: KillTree = Arc::new(harness_process::kill_process_tree);
        for pid in &remaining {
            kill_off_worker(&kill, *pid).await;
        }
        let sids: Vec<String> = self.sessions.lock().expect("sessions").keys().cloned().collect();
        for sid in &sids {
            self.close_session(sid);
        }
        remaining.len() + killed_residents
    }

    /// Whether this session has a live resident process.
    pub fn has_resident_process(&self, session_id: &str) -> bool {
        self.resident_sessions.lock().expect("resident_sessions").contains_key(session_id)
    }

    /// Closes only the resident process. The session keeps its `conversation_id` for a return to `-p`.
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

    /// On close or for a new window: removes the session's `agent.md` directory, its state and its resident process.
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
                    model_id: model_id.to_owned(),
                    workspace_root: workspace_root.to_owned(),
                    system_layers: system_layers.to_vec(),
                    conversation_id: None,
                    was_interrupted: false,
                    last_active_tool: None,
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
}
