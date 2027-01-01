//! The tools a bridge lists. A catalog is pinned by its digest, so that a turn and the forks of its cache see the same bytes.

use super::*;

pub(crate) const DEFAULT_SUBAGENT_MAX_ROLLOVERS: u64 = 12;

pub(crate) fn advertise_subagent_rollover_budget(tools: &mut [Value], schema: &str) {
    if let Some(subagent) = tools.iter_mut().find(|tool| tool["name"] == "subagent") {
        subagent[schema]["properties"]["max_rollovers"] = json!({
            "type": "integer", "minimum": 0, "default": DEFAULT_SUBAGENT_MAX_ROLLOVERS,
            "description": "Hard cap on context rollovers in this subagent dispatch (default 12). Rollovers continue while windows record progress; two windows in a row without progress interrupt it with status paused."
        });
        subagent[schema]["properties"]["done_when"] = json!({
            "type": "string",
            "description": "Completion criteria carried across context windows; the subagent answers each as met, unmet or improvable."
        });
    }
}

pub(super) const MAX_SESSION_CATALOGS: usize = 16;

/// The tool catalogs of a session, the one used last at the end. A bridge asks for its catalog by the ID, so one that
/// is still in use must not make room for new ones.
#[derive(Default)]
pub(super) struct BoundedCatalogs(pub(super) Vec<(String, Arc<[Value]>)>);

impl BoundedCatalogs {
    pub(super) fn get(&mut self, id: &str) -> Option<&Arc<[Value]>> {
        let at = self.0.iter().position(|(known, _)| known == id)?;
        let used = self.0.remove(at);
        self.0.push(used);
        self.0.last().map(|(_, tools)| tools)
    }

    pub(super) fn insert(&mut self, id: String, tools: Arc<[Value]>) -> Arc<[Value]> {
        self.0.retain(|(known, _)| *known != id);
        if self.0.len() >= MAX_SESSION_CATALOGS {
            self.0.remove(0);
        }
        self.0.push((id, Arc::clone(&tools)));
        tools
    }

    pub(super) fn get_or_insert_with(&mut self, id: String, make: impl FnOnce() -> Arc<[Value]>) -> Arc<[Value]> {
        match self.get(&id) {
            Some(existing) => Arc::clone(existing),
            None => self.insert(id, make()),
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Arc<[Value]>)> {
        self.0.iter().map(|(id, tools)| (id, tools))
    }

    pub(super) fn replace_all(&mut self, items: impl IntoIterator<Item = (String, Arc<[Value]>)>) {
        self.0.clear();
        for (id, tools) in items {
            self.insert(id, tools);
        }
    }
}

/// What a run adds to the tools of its session.
#[derive(Clone, Copy, Default)]
pub(crate) struct CatalogOptions {
    /// The model may set the effort of its next requests.
    pub(crate) effort: bool,
    /// Shells and scripts may go on in the background.
    pub(crate) jobs: bool,
    /// Children open new windows by themselves: the model may say how many, and when the work of a child is done.
    pub(crate) child_budget: bool,
}

#[derive(Clone)]
pub struct PinnedBridgeCatalog {
    pub id: String,
    pub tools: Arc<[Value]>,
}

fn is_external_offer(name: &str) -> bool {
    harness_tools::mcp::is_mcp_tool_name(name) || harness_tools::mcp::lazy::is_lazy_tool(name)
}

pub(super) fn mcp_definition(tool: &Value) -> Value {
    json!({
        "name": tool["name"],
        "description": tool["description"],
        "inputSchema": tool["parameters"],
    })
}

impl SessionMcpRegistration {
    pub(super) fn builtins(&self) -> Vec<Value> {
        let readonly = self.tool_runner.readonly_tool_access();
        bridge_tool_definitions(
            readonly.is_some(),
            self.access.browser_enabled,
            self.access.disable_subagent || self.access.subagents_off,
            readonly == Some(true),
        )
        .iter()
        .map(mcp_definition)
        .collect()
    }

    /// Keeps a list of tools under its digest, for the calls and the forks of the turn that offers it.
    pub(super) fn pin(&self, tools: Vec<Value>) -> PinnedBridgeCatalog {
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize MCP catalog")).to_hex().to_string();
        let tools = self.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        PinnedBridgeCatalog { id, tools }
    }
}

impl BridgeMcpServer {
    /// A fork child adopts the parent catalog verbatim; restrictions are enforced at execution time only.
    pub(crate) fn adopt_catalog(&self, session_id: &str, catalog: &PinnedBridgeCatalog) -> Result<(), String> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        reg.catalogs.lock().expect("mcp catalogs").insert(catalog.id.clone(), Arc::clone(&catalog.tools));
        Ok(())
    }

    /// Keeps a list that a turn of this session offers instead of the one that was made for it.
    pub(crate) fn pin_list(&self, session_id: &str, tools: Vec<Value>) -> Option<PinnedBridgeCatalog> {
        Some(self.inner.sessions.lock().expect("mcp_sessions").get(session_id)?.pin(tools))
    }

    /// The tools that the newest run of a session offers.
    #[cfg(test)]
    pub(crate) fn last_catalog(&self, session_id: &str) -> Vec<Value> {
        let sessions = self.inner.sessions.lock().unwrap();
        let catalogs = sessions[session_id].catalogs.lock().unwrap();
        let newest = catalogs.iter().last().expect("a pinned catalog").1.to_vec();
        newest
    }

    #[cfg(test)]
    pub(crate) fn pinned_catalog(&self, session_id: &str, id: &str) -> Option<PinnedBridgeCatalog> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let tools = sessions.get(session_id)?.catalogs.lock().expect("mcp catalogs").get(id).cloned()?;
        Some(PinnedBridgeCatalog { id: id.to_owned(), tools })
    }

    /// Exact current external schemas, for a warm eager window that can safely keep its old catalog after deployment.
    pub(crate) fn current_mcp_schemas(&self, session_id: &str) -> Vec<Value> {
        let runner =
            self.inner.sessions.lock().expect("mcp_sessions").get(session_id).map(|reg| Arc::clone(&reg.tool_runner));
        runner
            .filter(|runner| runner.readonly_tool_access().is_none())
            .map(|runner| runner.mcp_tools_schema())
            .unwrap_or_default()
    }

    /// Pin ordered bridge definitions for this request and its cache fork.
    /// Only the digest travels to the child environment (Windows process size limits).
    pub fn pin_tools(&self, session_id: &str, schema: &Value) -> Result<PinnedBridgeCatalog, String> {
        self.pin_catalog(session_id, schema, CatalogOptions::default())
    }

    /// Pins the tools of a run: those of its session, and what `options` add.
    pub(crate) fn pin_catalog(
        &self,
        session_id: &str,
        schema: &Value,
        options: CatalogOptions,
    ) -> Result<PinnedBridgeCatalog, String> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        let defs = schema["tools"].as_array().into_iter().flatten();
        let builtin_defs: Vec<_> = defs
            .clone()
            .filter(|tool| tool["name"].as_str().is_some_and(|name| name != "effort" && !is_external_offer(name)))
            .collect();
        let mut tools = reg.builtins();
        // Honour the session surface instead of advertising classic workspace tools in compact mode.
        if !builtin_defs.is_empty() {
            let wanted: std::collections::HashSet<&str> =
                builtin_defs.iter().filter_map(|t| t["name"].as_str()).collect();
            tools.retain(|t| t["name"].as_str().is_some_and(|n| n == "run_code" || wanted.contains(n)));
            if reg.tool_runner.readonly_tool_access().is_none() {
                for def in &builtin_defs {
                    if let Some(name) = def["name"].as_str().filter(|n| matches!(*n, "verify_targets" | "patch_proof"))
                    {
                        if !tools.iter().any(|t| t["name"] == name) {
                            tools.push(mcp_definition(def));
                        }
                    }
                }
            }
        }
        // Carry the session's run_code description (v2 text, feature notes) into the bridge catalog (readonly keeps its own text).
        let session_desc = schema["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["name"] == "run_code")
            .and_then(|t| t["description"].as_str());
        if let Some(desc) = session_desc {
            if reg.tool_runner.readonly_tool_access().is_none() {
                if let Some(rc) = tools.iter_mut().find(|t| t["name"] == "run_code") {
                    if rc["description"].as_str() != Some(desc) {
                        rc["description"] = json!(desc);
                    }
                }
            }
        }
        if reg.tool_runner.readonly_tool_access().is_none() {
            if options.effort && reg.effort_handler.is_some() {
                tools.push(mcp_definition(&effort_tool_schema()));
            }
            tools.extend(defs.filter(|tool| tool["name"].as_str().is_some_and(is_external_offer)).map(mcp_definition));
        }
        if options.jobs && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner()) {
            jobs::extend_catalog(&mut tools, "inputSchema");
        }
        if options.child_budget {
            advertise_subagent_rollover_budget(&mut tools, "inputSchema");
        }
        if !reg.access.is_subagent
            && !reg.access.disable_subagent
            && reg.tool_runner.readonly_tool_access().is_none()
            && self.inner.hot_deployer.lock().expect("hot deployer").is_some()
        {
            tools.push(mcp_definition(&deploy_hot_tool_schema()));
        }
        if reg.access.team_root || reg.access.team_lead {
            team::extend_catalog(&mut tools, reg.access.team_lead, reg.access.team_child);
        }
        if reg.access.team_root || reg.access.team_child {
            tools.push(team::tool_definition(reg.access.team_child, reg.access.team_child && reg.access.team_lead));
        }
        Ok(reg.pin(tools))
    }
}
