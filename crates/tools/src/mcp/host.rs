//! All servers: their configuration, their connections and the list of their tools.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};
use tokio::sync::Notify;

use super::connection::LiveStdioConnection;
use super::stdio::connect_stdio_server;
use super::{sort_mcp_tool_values, McpConfig, McpServerConfig, McpServerRuntimeStatus, McpToolInfo};

pub(super) enum ServerSlot {
    Disabled,
    Connecting(u64),
    Connected(Arc<LiveStdioConnection>),
    Error(String),
}

#[derive(Clone, Default)]
pub struct McpCatalogSnapshot {
    pub tools: Vec<McpToolInfo>,
    pub tool_schema_values: Vec<Value>,
    pub catalog_fingerprint: String,
    pub instructions_entries: Vec<String>,
}

type McpProbe = (String, McpServerConfig, u64);

/// What the settings page asks for.
enum Change<'a> {
    Config(McpConfig),
    /// A new connection for one server, or for all.
    Reconnect(Option<&'a str>),
}

pub(super) struct McpHostInner {
    pub(super) config: Mutex<McpConfig>,
    pub(super) slots: Mutex<BTreeMap<String, ServerSlot>>,
    snapshot: Mutex<McpCatalogSnapshot>,
    op_lock: std::sync::RwLock<()>,
    updates: Mutex<()>,
    probe_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    reconnect_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) slot_notify: Arc<Notify>,
    next_probe: AtomicU64,
    retired: Mutex<Vec<Arc<LiveStdioConnection>>>,
    pub(super) shutting_down: AtomicBool,
}

/// The MCP client: servers over stdio, their tool lists and permissions, and the life of their processes.
#[derive(Clone)]
pub struct McpHost {
    pub(super) inner: Arc<McpHostInner>,
}

impl Default for McpHost {
    fn default() -> Self {
        Self::new()
    }
}

impl McpHost {
    pub fn new() -> Self {
        let host = Self {
            inner: Arc::new(McpHostInner {
                config: Mutex::new(McpConfig::default()),
                slots: Mutex::new(BTreeMap::new()),
                snapshot: Mutex::new(McpCatalogSnapshot::default()),
                op_lock: std::sync::RwLock::new(()),
                updates: Mutex::new(()),
                probe_locks: Mutex::new(HashMap::new()),
                reconnect_locks: Mutex::new(HashMap::new()),
                slot_notify: Arc::new(Notify::new()),
                next_probe: AtomicU64::new(1),
                retired: Mutex::new(Vec::new()),
                shutting_down: AtomicBool::new(false),
            }),
        };
        host.rebuild_snapshot();
        host
    }

    pub fn config(&self) -> McpConfig {
        self.inner.config.lock().expect("mcp_config").clone()
    }

    pub fn snapshot(&self) -> McpCatalogSnapshot {
        self.inner.snapshot.lock().expect("mcp_snapshot").clone()
    }

    pub fn tools_schema_values(&self) -> Vec<Value> {
        self.inner.snapshot.lock().expect("mcp_snapshot").tool_schema_values.clone()
    }

    /// The small, stable model-facing surface when discovery is deferred. Connection and schema changes do not replace
    /// these wrappers. The full catalog remains available for discovery and the existing permission boundary.
    pub fn model_tools_schema_values(&self) -> Vec<Value> {
        let config = self.config();
        if config.eager_tool_definitions {
            return self.tools_schema_values();
        }
        if config.servers.values().any(|server| server.enabled) {
            return super::lazy::definitions();
        }
        Vec::new()
    }

    pub fn skills_entries(&self) -> Vec<String> {
        self.inner.snapshot.lock().expect("mcp_snapshot").instructions_entries.clone()
    }

    pub fn tool_info(&self, qualified_name: &str) -> Option<McpToolInfo> {
        self.inner
            .snapshot
            .lock()
            .expect("mcp_snapshot")
            .tools
            .iter()
            .find(|tool| tool.qualified_name == qualified_name)
            .cloned()
    }

    fn server_probe_lock(&self, name: &str) -> Arc<Mutex<()>> {
        let mut locks = self.inner.probe_locks.lock().expect("mcp probe_locks");
        Arc::clone(locks.entry(name.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    pub(super) fn server_reconnect_lock(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.inner.reconnect_locks.lock().expect("mcp reconnect_locks");
        Arc::clone(locks.entry(name.to_owned()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
    }

    /// Publish desired configuration before starting any stdio work.
    pub fn apply_config_background(&self, cfg: McpConfig) {
        self.spawn_probes(self.publish(Change::Config(cfg)).unwrap_or_default());
    }

    pub fn reconnect_server_background(&self, server: Option<&str>) -> Result<(), String> {
        self.spawn_probes(self.publish(Change::Reconnect(server))?);
        Ok(())
    }

    pub fn apply_config_sync(&self, cfg: McpConfig) -> McpCatalogSnapshot {
        self.probe(self.publish(Change::Config(cfg)).unwrap_or_default());
        self.snapshot()
    }

    pub fn reconnect_server_sync(&self, server: Option<&str>) -> Result<McpCatalogSnapshot, String> {
        self.probe(self.publish(Change::Reconnect(server))?);
        Ok(self.snapshot())
    }

    /// Makes the connection of one server again, unless it lives or somebody is already making it.
    pub(super) fn reconnect_if_dead_sync(&self, server: &str) -> Result<(), String> {
        let update = self.begin_update()?;
        let cfg = self.inner.config.lock().expect("mcp_config").servers.get(server).cloned();
        let cfg = cfg.ok_or_else(|| format!("unknown MCP server: {server}"))?;
        if !cfg.enabled {
            return Err(format!("MCP server '{server}' is disabled"));
        }
        let mut slots = self.inner.slots.lock().expect("mcp_slots");
        match slots.get(server) {
            Some(ServerSlot::Connected(conn)) if conn.is_alive() => return Ok(()),
            Some(ServerSlot::Connecting(_)) => return Ok(()),
            _ => {}
        }
        let generation = self.next_generation();
        if let Some(ServerSlot::Connected(lost)) = slots.insert(server.to_owned(), ServerSlot::Connecting(generation)) {
            self.inner.retired.lock().expect("mcp retired connections").push(lost);
        }
        drop(slots);
        self.slots_changed();
        drop(update);
        self.probe(vec![(server.to_owned(), cfg, generation)]);
        Ok(())
    }

    /// Changes of what is wanted take turns, and none starts during the shutdown.
    fn begin_update(&self) -> Result<MutexGuard<'_, ()>, String> {
        let update = self.inner.updates.lock().expect("mcp updates");
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err("MCP host is shutting down".to_owned());
        }
        Ok(update)
    }

    fn next_generation(&self) -> u64 {
        self.inner.next_probe.fetch_add(1, Ordering::Relaxed)
    }

    /// Shows new slots to everyone: a new list of tools, and a wake-up for the calls that wait for a connection.
    fn slots_changed(&self) {
        self.rebuild_snapshot();
        self.inner.slot_notify.notify_waiters();
    }

    /// Says what is wanted from now on and returns the connections to make. Short, and without I/O of a child process.
    fn publish(&self, change: Change<'_>) -> Result<Vec<McpProbe>, String> {
        let _update = self.begin_update()?;
        let mut current = self.inner.config.lock().expect("mcp_config");
        let (config, target) = match change {
            Change::Config(cfg) => (Some(cfg), None),
            Change::Reconnect(target) => (None, target),
        };
        let force = config.is_none();
        let cfg = config.as_ref().unwrap_or(&current);
        if let Some(target) = target {
            if !cfg.servers.contains_key(target) {
                return Err(format!("unknown MCP server: {target}"));
            }
        }
        let mut slots = self.inner.slots.lock().expect("mcp_slots");
        let mut retired = self.inner.retired.lock().expect("mcp retired connections");
        let mut prev = std::mem::take(&mut *slots);
        let mut probes = Vec::new();
        for (name, srv) in &cfg.servers {
            let old = prev.remove(name);
            let forced = force && target.is_none_or(|target| target == name);
            let keep = !forced
                && (force || current.servers.get(name) == Some(srv))
                && match old.as_ref() {
                    Some(ServerSlot::Connected(conn)) => conn.is_alive() || force,
                    Some(ServerSlot::Connecting(_)) => true,
                    Some(ServerSlot::Error(_)) => force,
                    _ => false,
                };
            let slot = if !srv.enabled {
                prev.extend(old.map(|slot| (name.clone(), slot)));
                ServerSlot::Disabled
            } else if keep {
                old.expect("existing MCP slot")
            } else {
                prev.extend(old.map(|slot| (name.clone(), slot)));
                let generation = self.next_generation();
                probes.push((name.clone(), srv.clone(), generation));
                ServerSlot::Connecting(generation)
            };
            slots.insert(name.clone(), slot);
        }
        retired.extend(prev.into_values().filter_map(|slot| match slot {
            ServerSlot::Connected(conn) => Some(conn),
            _ => None,
        }));
        drop(retired);
        drop(slots);
        if let Some(cfg) = config {
            *current = cfg;
        }
        drop(current);
        self.slots_changed();
        Ok(probes)
    }

    fn spawn_probes(&self, probes: Vec<McpProbe>) {
        if probes.is_empty() && self.inner.retired.lock().expect("mcp retired connections").is_empty() {
            return;
        }
        let host = self.clone();
        std::thread::spawn(move || host.probe(probes));
    }

    fn probe_is_current(&self, name: &str, generation: u64) -> bool {
        !self.inner.shutting_down.load(Ordering::Acquire)
            && matches!(self.inner.slots.lock().expect("mcp_slots").get(name),
                Some(ServerSlot::Connecting(current)) if *current == generation)
    }

    fn teardown_retired(&self) {
        let retired = std::mem::take(&mut *self.inner.retired.lock().expect("mcp retired connections"));
        for conn in retired {
            conn.teardown();
        }
    }

    pub(super) fn probe(&self, probes: Vec<McpProbe>) {
        let _op = self.inner.op_lock.read().expect("mcp_op");
        std::thread::scope(|scope| {
            scope.spawn(|| self.teardown_retired());
            for (name, cfg, generation) in probes {
                scope.spawn(move || self.probe_one(name, cfg, generation));
            }
        });
    }

    fn probe_one(&self, name: String, cfg: McpServerConfig, generation: u64) {
        let probe_lock = self.server_probe_lock(&name);
        let _probe_guard = probe_lock.lock().expect("mcp probe lock");
        let current = || self.probe_is_current(&name, generation);
        if !current() {
            return;
        }
        let result = connect_stdio_server(&name, &cfg, &|| !current());
        let _update = self.inner.updates.lock().expect("mcp updates");
        if !current() {
            // Dropping a connection can wait on its child process; do it outside the state lock.
            drop(_update);
            drop(result);
            self.inner.slot_notify.notify_waiters();
            return;
        }
        let slot = match result {
            Ok(conn) => ServerSlot::Connected(Arc::new(conn)),
            Err(err) => {
                eprintln!("[mcp-host] failed to connect MCP server '{name}': {err}");
                ServerSlot::Error(err)
            }
        };
        self.inner.slots.lock().expect("mcp_slots").insert(name, slot);
        self.slots_changed();
    }

    pub(super) fn rebuild_snapshot(&self) {
        // The slots stay locked until the snapshot is written, so an older one cannot replace a newer one.
        let slots = self.inner.slots.lock().expect("mcp_slots");
        // Sorted by server and name, like the slots and the tools of a connection.
        let mut tools = Vec::new();
        let mut instructions_entries = Vec::new();
        for (server, slot) in slots.iter() {
            let ServerSlot::Connected(conn) = slot else { continue };
            if conn.is_alive() {
                tools.extend(conn.tools.iter().cloned());
                let text = conn.instructions.as_deref().unwrap_or_default().replace("\r\n", "\n");
                if !text.trim().is_empty() {
                    instructions_entries.push(format!("[MCP:{server}] {}", text.trim()));
                }
            }
        }
        let mut tool_schema_values: Vec<Value> = tools.iter().map(McpToolInfo::to_tool_schema_value).collect();
        sort_mcp_tool_values(&mut tool_schema_values);
        instructions_entries.sort();
        instructions_entries.dedup();
        let serialized = serde_json::to_vec(&tool_schema_values).unwrap_or_default();
        let catalog_fingerprint = blake3::hash(&serialized).to_hex().to_string();
        *self.inner.snapshot.lock().expect("mcp_snapshot") =
            McpCatalogSnapshot { tools, tool_schema_values, catalog_fingerprint, instructions_entries };
    }

    pub fn statuses(&self) -> Vec<McpServerRuntimeStatus> {
        let cfg = self.inner.config.lock().expect("mcp_config").clone();
        let slots = self.inner.slots.lock().expect("mcp_slots");
        cfg.servers
            .iter()
            .map(|(name, srv)| McpServerRuntimeStatus::from_slot(name, srv.enabled, slots.get(name)))
            .collect()
    }

    pub fn settings_json(&self) -> Value {
        let _update = self.inner.updates.lock().expect("mcp updates");
        json!({ "config": self.config(), "runtime": self.status_json() })
    }

    pub fn status_json(&self) -> Value {
        let snap = self.snapshot();
        json!({
            "servers": self.statuses(),
            "catalog_fingerprint": snap.catalog_fingerprint,
            "tools": snap.tools,
        })
    }

    /// Ends every MCP process when the service stops, and waits for them.
    pub fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.slot_notify.notify_waiters();
        let _op = self.inner.op_lock.write().expect("mcp_op");
        let update = self.inner.updates.lock().expect("mcp updates");
        let slots = {
            let mut guard = self.inner.slots.lock().expect("mcp_slots");
            std::mem::take(&mut *guard)
        };
        self.rebuild_snapshot();
        drop(update);
        self.inner.slot_notify.notify_waiters();
        self.teardown_retired();
        for (_, slot) in slots {
            if let ServerSlot::Connected(conn) = slot {
                conn.teardown();
            }
        }
    }
}

impl Drop for McpHostInner {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        let slots = std::mem::take(&mut *self.slots.lock().expect("mcp_slots"));
        for (_, slot) in slots {
            if let ServerSlot::Connected(conn) = slot {
                conn.teardown();
            }
        }
    }
}
