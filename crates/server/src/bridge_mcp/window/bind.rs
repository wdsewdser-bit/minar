//! Which window a turn works in, and the tools that the model gets for it.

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
        let turn = turn.with_mistake_trial(mistake_trial);
        let (turn, mode) = match features.filter(|features| !features.changes_window_in_turn()) {
            Some(features) => (turn.with_thresholds(features), WindowMode::BetweenTurns),
            None => (turn.with_in_turn(features, reg.access.is_subagent), WindowMode::Actor),
        };
        if let Some(tools) = schema["tools"].as_array_mut() {
            extend(tools, "parameters", mode, mistake_trial, turn.numbered_experience);
            if reg.handoff_lookup {
                add_stored_lookup(tools, "parameters");
            }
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
        let of_client = reg.window.as_ref().filter(|w| w.kind() == WindowKind::ApiInTurn);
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
            result.closing_lines = turn.finish_tool(&name, input, &result, false).await;
            result
        })
    }

    /// Runs a tool of the window for a script. `None`: the session has no window that can answer it. What the window has to
    /// say about its size goes to the model with the result of the script.
    pub(crate) fn script_tool(
        &self,
        sid: &str,
        name: &str,
        input: Value,
        cancel: CancellationToken,
    ) -> Option<BoxFuture<Result<Value, String>>> {
        let (mut reg, turn) = {
            let sessions = self.inner.sessions.lock().expect("mcp_sessions");
            let reg = sessions.get(sid)?;
            // A client that runs its own loop has to end its step for a new window. Only the tool itself does that.
            let of_client = reg.window.as_ref().filter(|_| name != "context");
            let turn = reg.api_window.as_ref().or(of_client)?;
            (reg.clone(), Arc::clone(turn))
        };
        reg.turn_cancel = Arc::new(Mutex::new(cancel));
        let name = name.to_owned();
        Some(Box::pin(async move {
            let task = (name == "ledger_append").then(|| input["task_id"].as_str().unwrap_or_default().to_owned());
            let mut answer = turn.execute_tool(&reg, &name, input).await?;
            if let Some(open) = task.and_then(|task| turn.open_tasks_beside(&task)) {
                answer["open_tasks"] = json!(open);
            }
            Ok(answer)
        }))
    }

    /// Lets the model of a command line client open a new window before its turn is over. Each window of a run is a step
    /// of its own, but the counters are those of the run.
    pub(crate) fn window_in_turn(&self, turn: WindowTurn, features: &harness_types::HarnessFeatures) -> WindowTurn {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let Some(reg) = sessions.get(&turn.session) else { return turn };
        let turn = turn.with_in_turn(Some(features), reg.access.is_subagent);
        match reg.window.as_ref().filter(|w| w.in_turn && w.api_run(&turn.run)) {
            Some(previous) => turn.inherit(previous),
            None => turn,
        }
    }

    /// Adds the tools of the window to those of a turn whose model calls the tools itself. Returns the new list, and
    /// whether it offers `mistake_note`.
    pub(crate) fn pin_window_tools(
        &self,
        sid: &str,
        base: &PinnedBridgeCatalog,
        mode: WindowMode,
        mistake_notes: bool,
        numbered_experience: bool,
    ) -> Option<(PinnedBridgeCatalog, bool)> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        // The actor of the session opens the window.
        let reg = sessions.get(sid).filter(|reg| reg.automatic_window_access() && reg.actor.is_some())?;
        let mistake_notes = reg.mistake_trial_allowed(mistake_notes);
        let mut tools = base.tools.to_vec();
        extend(&mut tools, "inputSchema", mode, mistake_notes, numbered_experience);
        if reg.handoff_lookup || (mode == WindowMode::ClaudeSdk && reg.handoff_pictures.is_some()) {
            add_stored_lookup(&mut tools, "inputSchema");
        }
        Some((reg.pin(tools), mistake_notes))
    }

    /// The window that the last turn of a session worked in, if another one may follow it without the user. `None` while
    /// something of that turn still runs.
    pub(crate) fn idle_window(&self, session: &str) -> Option<Arc<WindowTurn>> {
        let (window, activity, tools) = {
            let sessions = self.inner.sessions.lock().expect("mcp_sessions");
            let reg = sessions.get(session)?;
            let window = reg.window.as_ref().or(reg.api_window.as_ref());
            let window = window.filter(|w| w.kind() != WindowKind::BetweenTurns)?;
            (Arc::clone(window), reg.activity.clone(), Arc::clone(&reg.tool_runner))
        };
        (!activity.is_active() && !tools.blocks_window_handoff()).then_some(window)
    }

    /// The first message of the window that the actor opens for this continuation. It has the ledger and the latest actions
    /// of the run that asked for it.
    pub(crate) async fn first_message_of_wake(
        &self,
        session: &str,
        wake: &AutoHandoff,
        store: &Store,
        dispatcher: &Dispatcher,
        features: &harness_types::HarnessFeatures,
    ) -> Option<String> {
        let reg = self.inner.sessions.lock().expect("mcp_sessions").get(session).filter(|_| wake.by_actor)?.clone();
        let (run, store, dispatcher) = (wake.origin_run.clone(), store.clone(), dispatcher.clone());
        let origin = WindowTurn::automatic(String::new(), session.to_owned(), run, store, dispatcher, None);
        Some(origin.with_features(features).first_message_of_actor(&reg, &[]).await)
    }
}
