//! Which window a turn works in: that of an API turn, of the Claude SDK or of the AGY command line.

use super::*;

impl BridgeMcpServer {
    /// The native codecs consume parameters; AGY pins the same tools as MCP inputSchema.
    pub(crate) fn bind_api_window(
        &self,
        sid: &str,
        schema: &mut Value,
        turn: WindowTurn,
        features: Option<&harness_types::HarnessFeatures>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let Some(reg) = sessions.get_mut(sid) else { return };
        reg.window = None;
        let previous = reg.api_window.take();
        if !reg.automatic_window_access() || reg.actor.is_none() {
            return;
        }
        let mistake_trial = reg.mistake_trial_allowed(turn.mistake_trial());
        let turn = turn.with_mistake_trial(mistake_trial).with_in_turn(features, reg.access.is_subagent);
        if let Some(tools) = schema["tools"].as_array_mut() {
            extend_automatic(tools, "parameters", mistake_trial, true);
            reg.api_window = Some(match previous {
                Some(w) if w.same_api_turn(&turn) => w,
                Some(w) if w.api_run(turn.run()) => Arc::new(turn.inherit(&w)),
                _ => Arc::new(turn),
            });
        }
    }

    fn api_window_of(&self, sid: &str, run: &str) -> Option<(SessionMcpRegistration, Arc<WindowTurn>)> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(sid)?;
        // A command line client calls its tools over MCP, and that looks for the window in the other place.
        let of_client = reg.window.as_ref().filter(|w| w.is_automatic() && w.in_turn);
        let turn = reg.api_window.as_ref().or(of_client).filter(|w| w.api_run(run))?;
        Some((reg.clone(), Arc::clone(turn)))
    }

    pub(crate) fn api_boundary(
        &self,
        sid: &str,
        run: &str,
        boundary: WindowBoundary,
    ) -> BoxFuture<Option<WindowVerdict>> {
        let active = self.api_window_of(sid, run);
        Box::pin(async move {
            let (mut reg, turn) = active?;
            // Only a run that goes on asks. The token here may be that of a provider step that has ended.
            reg.turn_cancel = Default::default();
            Some(turn.boundary(&reg, &boundary).await)
        })
    }

    pub(crate) fn api_switched(
        &self,
        sid: &str,
        run: &str,
        retained: Vec<(String, Value)>,
    ) -> BoxFuture<Option<String>> {
        let active = self.api_window_of(sid, run);
        Box::pin(async move {
            let (reg, turn) = active?;
            Some(turn.switched(&reg, &retained).await)
        })
    }

    pub(crate) fn api_tool(
        &self,
        sid: &str,
        run: &str,
        name: String,
        input: Value,
        cancel: CancellationToken,
        ordinary: Option<BoxFuture<ToolExecResult>>,
    ) -> BoxFuture<ToolExecResult> {
        let active = self.inner.sessions.lock().expect("mcp_sessions").get(sid).and_then(|reg| {
            let turn = reg.api_window.as_ref().filter(|w| w.api_run(run))?;
            Some((reg.clone(), Arc::clone(turn)))
        });
        let Some((mut reg, turn)) = active else {
            return ordinary.unwrap_or_else(|| Box::pin(async { jobs::failure("No active context window") }));
        };
        Box::pin(async move {
            reg.turn_cancel = Arc::new(Mutex::new(cancel));
            let mut result = match ordinary {
                Some(call) => call.await,
                None => turn.execute(&reg, &name, input.clone()).await,
            };
            // Keep receipts out of the JSON result and before actionable notes such as anti-slump advice.
            let receipts = turn.finish_tool(&name, input, &result, false).await;
            result
                .harness_notes
                .splice(..0, receipts.into_iter().map(|line| ("history".into(), format!("{name} {line}"))));
            result
        })
    }

    /// The window of a child that has no actor: its model cannot open a new one.
    pub(crate) fn pin_agy_window(
        &self,
        sid: &str,
        base: PinnedBridgeCatalog,
        run: String,
        store: Store,
        dispatcher: Dispatcher,
        limit: Option<u64>,
        enable_mistake_notes: bool,
    ) -> (PinnedBridgeCatalog, Option<Arc<WindowTurn>>) {
        let turn = WindowTurn::automatic(String::new(), sid.to_owned(), run, store, dispatcher, limit)
            .with_mistake_trial(enable_mistake_notes);
        self.bind_agy_window(sid, base, turn, None)
    }

    /// The window of a step that the command line client of AGY runs. With `in_turn`, the settings of the session, its
    /// model may open a new one before the turn is over.
    pub(crate) fn bind_agy_window(
        &self,
        sid: &str,
        base: PinnedBridgeCatalog,
        turn: WindowTurn,
        in_turn: Option<&harness_types::HarnessFeatures>,
    ) -> (PinnedBridgeCatalog, Option<Arc<WindowTurn>>) {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let Some(reg) = sessions
            .get(sid)
            .filter(|reg| reg.automatic_window_access() && (reg.actor.is_some() || reg.access.is_subagent))
        else {
            return (base, None);
        };
        let in_turn = in_turn.filter(|_| reg.actor.is_some());
        let mistake_trial = reg.mistake_trial_allowed(turn.mistake_trial());
        let mut tools = base.tools.to_vec();
        extend_automatic(&mut tools, "inputSchema", mistake_trial, in_turn.is_some());
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize MCP catalog")).to_hex().to_string();
        let tools = reg.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        let mut turn = turn.with_mistake_trial(mistake_trial);
        turn.catalog.clone_from(&id);
        if in_turn.is_some() {
            turn = turn.with_in_turn(in_turn, reg.access.is_subagent);
            // Each window of a run is a step of its own, but the counters are those of the run.
            if let Some(previous) = reg.window.as_ref().filter(|w| w.in_turn && w.api_run(&turn.run)) {
                turn = turn.inherit(previous);
            }
        }
        (PinnedBridgeCatalog { id, tools }, Some(Arc::new(turn)))
    }

    pub(crate) fn pin_claude_window(
        &self,
        session: &str,
        base: &PinnedBridgeCatalog,
        enable_mistake_notes: bool,
    ) -> Option<(String, bool)> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session).filter(|r| r.actor.is_some() && r.window_access())?;
        let has_window = base.tools.iter().any(|t| t["name"] == "ledger_append");
        let has_mistake_trial = base.tools.iter().any(|t| t["name"] == MISTAKE_TOOL);
        let mistake_trial = reg.mistake_trial_allowed(enable_mistake_notes);
        if has_window && has_mistake_trial == mistake_trial {
            return Some((base.id.clone(), mistake_trial)); // Fork already has the exact SDK directory.
        }
        let mut tools: Vec<_> = base.tools.iter().filter(|t| t["name"] != MISTAKE_TOOL).cloned().collect();
        if !has_window {
            tools.extend(definitions());
        }
        if mistake_trial {
            tools.push(mistake_definition());
        }
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize SDK catalog")).to_hex().to_string();
        reg.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        Some((id, mistake_trial))
    }

    pub(crate) fn idle_claude_window(&self, session: &str) -> Option<Arc<WindowTurn>> {
        let (window, activity, tools) = {
            let sessions = self.inner.sessions.lock().expect("mcp_sessions");
            let reg = sessions.get(session)?;
            (reg.window.clone().filter(|w| !w.is_automatic())?, reg.activity.clone(), Arc::clone(&reg.tool_runner))
        };
        (!activity.is_active() && !tools.blocks_window_handoff()).then_some(window)
    }
}
