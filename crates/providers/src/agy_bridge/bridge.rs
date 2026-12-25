mod control;
mod keepalive;
mod turn;
mod usage;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::resident_stream::{kill_and_remove_resident, Residents};
use super::{
    cleanup_owned_harness_agents, conversation_data_bytes, kill_off_worker, model_context_window, remove_session_agent,
    resident_stream, resolve_agy_bin, KillTree, SystemAgyCommandRunner,
};
use crate::bridge_turn::TurnControl;
use crate::{AgyBridgeConfig, AgyCommandRunner};
use keepalive::AgyLaunch;
use turn::KnownVersion;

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

impl AgySessionState {
    /// The next turn starts with a hint that this one was cut off, and during which tool.
    pub(super) fn interrupted(&mut self, last_tool: Option<String>) {
        self.was_interrupted = true;
        self.last_active_tool = last_tool;
    }
}

/// A running turn as the rest of the bridge sees it.
struct ActiveAgyTurn {
    control: TurnControl,
    /// Set for a turn in the resident process.
    resident: Option<ActiveResident>,
}

struct ActiveResident {
    /// The token of the caller: the turn ends with it.
    cancel: CancellationToken,
    /// Ends the process together with the turn.
    retire: Arc<AtomicBool>,
}

/// Runs turns on the official `agy` command line client.
pub struct AgyBridge {
    keepalive_launches: Arc<Mutex<HashMap<String, AgyLaunch>>>,
    config: AgyBridgeConfig,
    runner: Arc<dyn AgyCommandRunner>,
    usage_probe: Arc<crate::agy_usage::UsageProbe>,
    /// One quota probe per account login directory; `usage_probe` is the default login.
    account_usage: Mutex<HashMap<PathBuf, Arc<crate::agy_usage::UsageProbe>>>,
    version: Arc<KnownVersion>,
    concurrency: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<AgySessionState>>>>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveAgyTurn>>>,
    resident_sessions: Residents,
    disabled_residents: Arc<Mutex<HashSet<String>>>,
    /// The children still running, for the cleanup at shutdown.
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
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        self.usage_probe.shutdown().await;
        let account_usage: Vec<_> = self.account_usage.lock().expect("account_usage").values().cloned().collect();
        for probe in account_usage {
            probe.shutdown().await;
        }
        let running: Vec<TurnControl> = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.values().map(|turn| turn.control.clone()).collect()
        };
        for turn in &running {
            // The second request skips the grace period of a running tool.
            turn.stop();
            turn.stop();
        }
        let _ = tokio::time::timeout(timeout, async {
            for turn in &running {
                turn.over_within(timeout).await;
            }
        })
        .await;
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
        if let Some(resident) = turns.get(session_id).and_then(|turn| turn.resident.as_ref()) {
            resident.retire.store(true, Ordering::Release);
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
