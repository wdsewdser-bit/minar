//! Shared task ledger and Claude SDK window policy. Only the bridge
//! holding the turn nonce can prepare or commit a native switch.
use super::*;
use crate::{replay::Dispatcher, runtime_bridge::commit_event};
use harness_context::LedgerNoteEntry;
use harness_context::STANDING_LABEL;
use harness_runtime::rewind::{BridgeFirstRequestMetrics, NativeHandoffCommit};
use harness_runtime::{WindowBoundary, WindowVerdict};
use harness_store::Store;
use harness_types::{features::ContextThresholds, handoff_prompt::HANDOFF_PROMPT};
use serde::Serialize;

const ACTION: &str = "context.bridge_action";
const FALLBACK_LIMIT: u64 = 256_000;
const DEFAULT_GROWTH_TOKENS: u64 = 60_000;
mod anchors;
mod auto_wake;
mod handoff;
mod history;
mod ledger;
mod prompt;
mod schema;
mod timing;
use anchors::snippets;
use handoff::*;
use history::*;
use ledger::*;
use prompt::*;
use schema::*;
use timing::*;

pub(crate) use auto_wake::{AutoHandoff, AUTO_WAKE_DELAY, AUTO_WAKE_KIND, AUTO_WAKE_PROMPT, AUTO_WAKE_VALID};
pub(super) use handoff::handle;
pub(crate) use ledger::ledger_evidence;
pub(super) use ledger::MISTAKE_TOOL;
pub(crate) use schema::tool;
pub(super) use schema::{definitions, extend_automatic, mistake_definition};
#[cfg(test)]
mod tests;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Window {
    native: String,
    request: String,
    tokens: u64,
    // Net growth since the first measured request, not cumulative billed input.
    // An old saved window has no trustworthy baseline; use its request count.
    opening_tokens: Option<u64>,
    cost_hint_sent: bool,
    requests: u64,
    notified: u8,
    force_asked: bool,
    /// 子代理：本窗口是否有进展、此前连续无进展数 / Child: progress in this window and stalled windows before it.
    run: String,
    progressed: bool,
    stalled: u64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct State {
    window: Window,
    #[serde(skip)]
    pending: Option<Pending>,
    requested: bool,
    batch_ledger_failed: bool,
    #[serde(skip)]
    high_context_hint_sent: bool,
    rollovers: u64,
    model_requested: bool,
    #[serde(default)]
    continue_after_turn: bool,
    observed: bool,
    terminal_normal: bool,
    failed_requested_native: Option<String>,
    #[serde(default)]
    voluntary_retry_used: bool,
    failed_hard_native: Option<String>,
    degraded: bool,
}

pub(crate) struct WindowTurn {
    pub(super) catalog: String,
    pub(super) nonce: String,
    session: String,
    run: String,
    backend: String,
    route: Option<(String, String)>,
    after_turn: Option<AutoHandoff>,
    mistake_trial: bool,
    store: Store,
    dispatcher: Dispatcher,
    limit: u64,
    thresholds: ContextThresholds,
    cooldown: u64,
    cooldown_tokens: u64,
    cost_hint_tokens: u64,
    rollover_budget: Option<u64>,
    /// Native API channel: the actor asks this controller at each tool boundary.
    in_turn: bool,
    child: bool,
    budget_exhausted: std::sync::atomic::AtomicBool,
    exhausted_rollovers: AtomicU64,
    /// Shared by the controllers of one turn: a tool call may still use the old one when a new one takes over.
    state: Arc<tokio::sync::Mutex<State>>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct HotWindowTurn {
    catalog: String,
    nonce: String,
    session: String,
    run: String,
    backend: String,
    route: Option<(String, String)>,
    after_turn: Option<AutoHandoff>,
    #[serde(default)]
    mistake_trial: bool,
    limit: u64,
    thresholds: ContextThresholds,
    cooldown: u64,
    #[serde(default = "default_growth_tokens")]
    cooldown_tokens: u64,
    #[serde(default)]
    cost_hint_tokens: u64,
    rollover_budget: Option<u64>,
    #[serde(default)]
    in_turn: bool,
    #[serde(default)]
    child: bool,
    budget_exhausted: bool,
    exhausted_rollovers: u64,
    state: State,
}

impl WindowTurn {
    pub(super) async fn snapshot_hot(&self) -> Result<HotWindowTurn, String> {
        let state = self.state.lock().await;
        if state.pending.is_some() {
            return Err("Claude window prepare has not committed or failed".into());
        }
        use std::sync::atomic::Ordering::Relaxed;
        Ok(HotWindowTurn {
            catalog: self.catalog.clone(),
            nonce: self.nonce.clone(),
            session: self.session.clone(),
            run: self.run.clone(),
            backend: self.backend.clone(),
            route: self.route.clone(),
            after_turn: self.after_turn.clone(),
            mistake_trial: self.mistake_trial,
            limit: self.limit,
            thresholds: self.thresholds.clone(),
            cooldown: self.cooldown,
            cooldown_tokens: self.cooldown_tokens,
            cost_hint_tokens: self.cost_hint_tokens,
            rollover_budget: self.rollover_budget,
            in_turn: self.in_turn,
            child: self.child,
            budget_exhausted: self.budget_exhausted.load(Relaxed),
            exhausted_rollovers: self.exhausted_rollovers.load(Relaxed),
            state: state.clone(),
        })
    }

    pub(super) fn restore_hot(saved: HotWindowTurn, store: Store, dispatcher: Dispatcher) -> Self {
        Self {
            catalog: saved.catalog,
            nonce: saved.nonce,
            session: saved.session,
            run: saved.run,
            backend: saved.backend,
            route: saved.route,
            after_turn: saved.after_turn,
            mistake_trial: saved.mistake_trial,
            store,
            dispatcher,
            limit: saved.limit,
            thresholds: saved.thresholds,
            cooldown: saved.cooldown,
            cooldown_tokens: saved.cooldown_tokens,
            cost_hint_tokens: saved.cost_hint_tokens,
            rollover_budget: saved.rollover_budget,
            in_turn: saved.in_turn,
            child: saved.child,
            budget_exhausted: saved.budget_exhausted.into(),
            exhausted_rollovers: saved.exhausted_rollovers.into(),
            state: Arc::new(tokio::sync::Mutex::new(saved.state)),
        }
    }
}

fn default_growth_tokens() -> u64 {
    DEFAULT_GROWTH_TOKENS
}

fn configured_thresholds() -> ContextThresholds {
    let mut limits = harness_types::features::ContextLimits::default();
    if let Some(thresholds) = std::env::var("HARNESS_CLAUDE_HANDOFF_THRESHOLDS")
        .ok()
        .and_then(|v| serde_json::from_str::<ContextThresholds>(&v).ok())
    {
        let mut proposed = limits.clone();
        proposed.thresholds = thresholds;
        if proposed.validate().is_ok() {
            limits = proposed;
        }
    }
    limits.thresholds
}

fn number(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl WindowTurn {
    pub(crate) fn automatic(
        catalog: String,
        session: String,
        run: String,
        store: Store,
        dispatcher: Dispatcher,
        limit: Option<u64>,
    ) -> Self {
        let mut state = State::default();
        state.window.native = run.clone();
        Self {
            catalog,
            nonce: String::new(),
            session,
            run,
            backend: "automatic".into(),
            route: None,
            after_turn: None,
            mistake_trial: false,
            store,
            dispatcher,
            limit: limit.unwrap_or(FALLBACK_LIMIT).max(1),
            thresholds: ContextThresholds::default(),
            cooldown: 0,
            cooldown_tokens: 0,
            cost_hint_tokens: 0,
            rollover_budget: None,
            in_turn: false,
            child: false,
            budget_exhausted: false.into(),
            exhausted_rollovers: 0.into(),
            state: Arc::new(tokio::sync::Mutex::new(state)),
        }
    }

    pub(super) fn is_automatic(&self) -> bool {
        self.backend == "automatic"
    }

    pub(super) fn api_run(&self, run: &str) -> bool {
        self.run == run
    }

    pub(super) fn run(&self) -> &str {
        &self.run
    }

    pub(super) fn same_api_turn(&self, next: &Self) -> bool {
        self.run == next.run && self.limit == next.limit && self.mistake_trial == next.mistake_trial
    }

    // Actor windows seal the same ledger notes in Layer 3. Standalone AGY children
    // have no tower, so rebuild the continuation from their own durable stream.
    pub(crate) fn child_resume_prompt(&self, brief: &str, summary: &str) -> Result<Option<String>, String> {
        let entries = self.entries(None)?;
        if entries.is_empty() {
            return Ok(None);
        }
        let ledger = self.handoff_ledger(entries, false)?;
        Ok(Some(prepare_prompt([brief, "", &ledger, "[]", "[]"], Some(summary), 3).0))
    }

    pub(crate) fn new(
        catalog: String,
        session: String,
        run: String,
        backend: String,
        store: Store,
        dispatcher: Dispatcher,
        limit: Option<u64>,
    ) -> Result<Self, String> {
        let limit = number("HARNESS_CLAUDE_HANDOFF_LIMIT_TOKENS", limit.unwrap_or(FALLBACK_LIMIT)).max(1);
        let nonce = auth::random_secret().map_err(|e| e.to_string())?;
        let key = format!("claude_window:{session}");
        let mut window: Window = store
            .read_with(|c| {
                Ok(c.query_row("SELECT value_json FROM meta WHERE key=?1", [&key], |r| r.get::<_, String>(0)).ok())
            })
            .map_err(|e| e.to_string())?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if window.run != run {
            window.run.clone_from(&run);
            window.progressed = false;
            window.stalled = 0;
        }
        Ok(Self {
            catalog,
            nonce,
            session,
            run,
            backend,
            route: None,
            after_turn: None,
            mistake_trial: false,
            store,
            dispatcher,
            limit,
            thresholds: configured_thresholds(),
            in_turn: false,
            child: false,
            cooldown: number("HARNESS_CLAUDE_HANDOFF_COOLDOWN_REQUESTS", 30),
            cooldown_tokens: number("HARNESS_CLAUDE_HANDOFF_COOLDOWN_TOKENS", DEFAULT_GROWTH_TOKENS),
            // Opt-in experiment, independent of the mandatory context safety limits.
            cost_hint_tokens: number("HARNESS_CLAUDE_HANDOFF_COST_HINT_TOKENS", 0),
            rollover_budget: None,
            budget_exhausted: false.into(),
            exhausted_rollovers: 0.into(),
            state: Arc::new(tokio::sync::Mutex::new(State { window, ..State::default() })),
        })
    }

    /// Give a native API window the same thresholds, cooldown and window state as a Claude one.
    pub(crate) fn with_in_turn(mut self, features: Option<&harness_types::HarnessFeatures>, child: bool) -> Self {
        self.in_turn = true;
        self.child = child;
        self.thresholds = configured_thresholds();
        if let Some(features) = features {
            self.thresholds = features.apply_handoff_thresholds(self.thresholds);
        }
        self.cooldown = number("HARNESS_CLAUDE_HANDOFF_COOLDOWN_REQUESTS", 30);
        self.cooldown_tokens = number("HARNESS_CLAUDE_HANDOFF_COOLDOWN_TOKENS", DEFAULT_GROWTH_TOKENS);
        self.cost_hint_tokens = number("HARNESS_CLAUDE_HANDOFF_COST_HINT_TOKENS", 0);
        // A rebuilt controller must not treat the first window's ledger as fresh.
        if let Ok(Some(native)) = self.store.read_with(|c| Ok(c.query_row(
            "SELECT json_extract(payload_json,'$.new_native_session') FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3 ORDER BY seq DESC LIMIT 1",
            (&self.session,&self.run,API_WINDOW), |r| r.get::<_, String>(0)).ok())) {
            self.own_state().window.native = native;
        }
        self
    }

    /// The state of a controller that nobody else uses yet.
    fn own_state(&mut self) -> &mut State {
        Arc::get_mut(&mut self.state).expect("a new controller shares its state with nobody").get_mut()
    }

    /// Keeps the counters when the controller is rebuilt within one turn, for example for a new limit of the model.
    pub(super) fn inherit(mut self, previous: &Self) -> Self {
        self.state = Arc::clone(&previous.state);
        self
    }

    /// 设置里配了换窗阈值就以它为准，没配才用默认值或环境变量 / Configured thresholds win over the default and the env override.
    pub(crate) fn with_features(mut self, features: &harness_types::HarnessFeatures) -> Self {
        self.thresholds = features.apply_handoff_thresholds(self.thresholds);
        self
    }

    pub(crate) fn with_mistake_trial(mut self, enabled: bool) -> Self {
        self.mistake_trial = enabled;
        self
    }

    pub(super) fn mistake_trial(&self) -> bool {
        self.mistake_trial
    }

    pub(crate) fn with_route(mut self, provider: String, model: String, after_turn: Option<AutoHandoff>) -> Self {
        self.route = Some((provider, model));
        self.after_turn = after_turn;
        self
    }

    pub(crate) async fn bridge_options(&self, endpoint: &str, native: Option<&str>) -> Value {
        let mut options = json!({"catalog_id":self.catalog,"endpoint":endpoint.replace("/mcp/tool","/mcp/window"),"nonce":self.nonce,
            "after_turn":self.after_turn.is_some(),"on_resume":self.rollover_budget.is_some()});
        if let Some(native) = native.filter(|_| self.rollover_budget.is_some()) {
            if let Some(tokens) = self.resume_input_tokens(&self.state.lock().await.window, native).ok().flatten() {
                options["resume_input_tokens"] = json!(tokens);
            }
        }
        options
    }

    /// Where a window belongs. The page shows the advice of an API window. The one of a Claude window is for the model.
    fn source(&self) -> &'static str {
        if self.in_turn {
            "api"
        } else {
            "claude_sdk"
        }
    }

    fn event(&self, kind: &str, value: Value) -> Result<u64, String> {
        commit_event(&self.dispatcher, &self.session, kind, Some(&self.run), value, None, auth::now_ms())
            .map_err(|e| e.to_string())
    }

    fn persist(&self, window: &Window) -> Result<(), String> {
        // Never write native window state into Claude's resume slot.
        if self.is_automatic() {
            return Ok(());
        }
        let key = format!("claude_window:{}", self.session);
        let value = serde_json::to_string(window).map_err(|e| e.to_string())?;
        self.store.write_with(move |tx,_| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (key,value))?;
            Ok(())
        }).map_err(|e|e.to_string())
    }

    pub(super) async fn finish_tool(
        &self,
        name: &str,
        input: Value,
        result: &ToolExecResult,
        detached: bool,
    ) -> Vec<String> {
        let mut state = self.state.lock().await;
        if state.degraded {
            return Vec::new();
        }
        let rollovers = state.rollovers;
        let window = &mut state.window;
        let mut lines = Vec::new();
        if self.rollover_budget.is_some() && result.applied_file_changes > 0 && !window.progressed {
            window.progressed = true;
            let _ = self.persist(window);
        }
        // Keep the original JSON result intact; receipt text follows any context hint.
        let ledger_task = (name == "ledger_append").then(|| input["task_id"].as_str().unwrap_or_default().to_owned());
        if !tool(name) {
            let image_refs: Vec<_> = result.images.iter().map(|image| &image.blob).collect();
            match self.event(ACTION, json!({"name":name,"input":input,"output":result.output,"is_error":result.is_error,"mutated":result.applied_file_changes>0 || detached,
                "images":result.images,"output_refs":image_refs})) {
                Ok(seq) => lines.push(format!("[#{seq}]")),
                Err(err) => lines.push(format!("History record unavailable: {err}")),
            }
        }
        if self.in_turn {
            self.refresh_api(window);
        }
        let level = self.level(window.tokens);
        if self.is_automatic() && !self.in_turn {
            // The CLI owns this loop: in-turn switching is not implemented for the CLI-owned loop.
            if let Ok(tokens) = self.last_context_tokens() {
                let current = self.level(tokens);
                if current > window.notified && ledger_task.is_none() {
                    lines.push(reminder(current, tokens, self.limit, false));
                }
                if current == 0 || current > window.notified {
                    window.notified = current;
                }
            }
        } else if level > window.notified {
            if level == 3 {
                let message = reminder(level, window.tokens, self.limit, true);
                if self
                    .event(
                        "context.handoff_advised",
                        json!({"level":"force","source":self.source(),"native":window.native,
                    "current_usage_tokens":window.tokens,"effective_limit":self.limit,"message":message}),
                    )
                    .is_ok()
                {
                    window.notified = level;
                    lines.push(message);
                }
            } else {
                lines.push(reminder(level, window.tokens, self.limit, true));
                window.notified = level;
            }
            lines.extend(self.child_rollover_warning(rollovers, window));
            let _ = self.persist(window);
        }
        if let Some(task) = ledger_task {
            match crate::runtime_bridge::ledger_nudge::receipt(&self.store, &self.session, &task, auth::now_ms()) {
                Ok(Some(receipt)) => lines.push(receipt),
                Ok(None) => {}
                Err(error) => eprintln!("ledger receipt unavailable: {error}"),
            }
        }
        lines
    }

    pub(super) async fn execute(&self, reg: &SessionMcpRegistration, name: &str, input: Value) -> ToolExecResult {
        let read_history = name == "history" && input["action"] == "read";
        let result = self.execute_tool(reg, name, input).await;
        match result {
            Ok(value) => {
                let mut result = ToolExecResult::ok_readonly(serde_json::to_string_pretty(&value).unwrap_or_default());
                let record = &value["records"][0];
                if read_history && record["kind"] == ACTION && record.get("original").is_some() {
                    result.images = serde_json::from_value(record["original"]["images"].clone()).unwrap_or_default();
                }
                result
            }
            Err(error) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error) },
        }
    }

    async fn execute_tool(&self, reg: &SessionMcpRegistration, name: &str, input: Value) -> Result<Value, String> {
        let mut state = self.state.lock().await;
        if state.degraded || reg.turn_cancel.lock().expect("turn_cancel").is_cancelled() {
            return Err(
                if self.is_automatic() { "No active context window" } else { "No active Claude SDK window" }.into()
            );
        }
        if self.in_turn {
            self.refresh_api(&mut state.window);
        }
        match name {
            "context" => {
                let action = required(&input, "action", 10)?;
                if self.is_automatic() && !self.in_turn {
                    if action != "status" {
                        return Err("Window switches are automatic; use context(action:status)".into());
                    }
                    let tokens = self.last_context_tokens()?;
                    return Ok(json!({"enabled":true,"automatic":true,"input_tokens":tokens,
                        "limit":self.limit,"level":self.level(tokens)}));
                }
                if action == "new" {
                    if state.batch_ledger_failed {
                        return Err(LEDGER_BATCH_FAILED.into());
                    }
                    if self.rollover_budget.is_some_and(|limit| state.rollovers >= limit) {
                        return Err(self.pause_message(state.rollovers));
                    }
                    if self.child_must_stop(&state) {
                        // 还能补记进展后换窗，不让子代理以为已被中断 / Recoverable: record progress, then ask again.
                        return Err("This window and the previous one record no progress yet. Record what changed with ledger_append (new next_step, status or evidence), then call context(action:new) again.".into());
                    }
                    if state.failed_hard_native.as_deref() == Some(state.window.native.as_str()) {
                        return Err(
                            "The hard-limit handoff failed in this window; no further attempts this run.".into()
                        );
                    }
                    if state.failed_requested_native.as_deref() == Some(state.window.native.as_str()) {
                        return Err(if state.voluntary_retry_used {
                            "The voluntary handoff retry failed; no more voluntary retries in this window this run."
                        } else {
                            "Handoff failed. After new progress (changed next_step, task status or evidence), update the ledger before retrying once."
                        }.into());
                    }
                    if let Some(reason) = self.voluntary(&state.window, true)? {
                        return Err(reason);
                    }
                    // A rejected tool call must not veto a later after-turn handoff.
                    state.model_requested = true;
                    state.requested = true;
                    Ok(
                        json!({"requested":true,"message":"Switch requested, not yet approved. It will be decided after the complete tool batch; do not repeat completed work."}),
                    )
                } else if action == "status" {
                    let mut status = json!({"enabled":true,"input_tokens":state.window.tokens,"limit":self.limit,
                        "level":self.level(state.window.tokens),"requests_in_window":state.window.requests,
                        "ledger_fresh":self.fresh(&state.window.native)?});
                    if let Some(limit) = self.rollover_budget {
                        if limit.saturating_sub(state.rollovers) <= 2 {
                            status["rollovers"] = json!(state.rollovers);
                            status["max_rollovers"] = json!(limit);
                        }
                        if let Some(warning) = self.child_rollover_warning(state.rollovers, &state.window) {
                            status["warning"] = json!(warning);
                        }
                    } else {
                        let switched = self.was_switched(&state.window.native)?;
                        let (tokens, requests) = self.cooldown_left(&state.window, switched, true);
                        status["cooldown_requests"] = json!(self.cooldown);
                        status["cooldown_tokens"] = json!(self.cooldown_tokens);
                        status["cooldown_remaining_tokens"] = json!(tokens);
                        status["cooldown_remaining_requests"] = json!(requests);
                    }
                    Ok(status)
                } else {
                    Err("Expected action status or new".into())
                }
            }
            "ledger_append" => {
                let result = async {
                    // This is a one-turn control, not project memory and not a
                    // durable instruction to every reader of this task ledger.
                    let mut input = input;
                    let armed = match input.as_object_mut().and_then(|m| m.remove("continue_after_turn")) {
                        Some(value) => value.as_bool().ok_or("continue_after_turn must be a boolean")?,
                        None => false,
                    };
                    let add = match input.as_object_mut().and_then(|m| m.remove("add")) {
                        Some(value) => value.as_bool().ok_or("add must be a boolean")?,
                        None => false,
                    };
                    let mut entry: Entry = serde_json::from_value(input).map_err(|e| e.to_string())?;
                    // Checked before adding, so that a missing new text is not hidden by the stored one.
                    entry.validate()?;
                    let previous = self.entries(Some(&entry.task_id))?;
                    let prior = |field: &str| previous.iter()
                        .find_map(|e| e[field].as_str().filter(|s| !s.trim().is_empty()))
                        .unwrap_or_default().to_owned();
                    // Sticky, model-written only: omitted keeps the stored value, add appends the
                    // model's new lines, anything else replaces it.
                    let prior_standing = prior("standing");
                    if add {
                        let old = previous.first().and_then(|e| e["text"].as_str()).unwrap_or_default();
                        // A decision is classified by its prefix, so it stays an entry of its own.
                        if ![old, entry.text.as_str()].iter().any(|t| t.trim_start().starts_with("Decision:")) {
                            entry.text = add_lines(old, &entry.text);
                        }
                        entry.standing = add_lines(&prior_standing, &entry.standing);
                        entry.work_style = add_lines(&prior("work_style"), &entry.work_style);
                        entry.validate().map_err(|e| format!("With the stored lines, {e}. Nothing was saved. Send that field condensed in full, without add"))?;
                    }
                    if entry.work_style.trim().is_empty() { entry.work_style = prior("work_style"); }
                    if armed && self.is_automatic() { return Err("continue_after_turn requires Claude SDK".into()); }
                    if armed && (entry.status != "in_progress" || self.rollover_budget.is_some()) {
                        return Err("continue_after_turn requires a main-session in_progress entry".into());
                    }
                    if let Some(seq) = entry.progress_seq {
                        if entry.status != "in_progress" || self.progress_snapshot(&self.run, seq)?.is_none() {
                            return Err("progress_seq must refer to a current, successful, non-mutating progress check in this run for an in_progress task".into());
                        }
                    }
                    for seq in &entry.evidence {
                        if !self.successful_evidence(*seq)? {
                            return Err(format!(
                                "Evidence #{seq} is not a successful tool result in this session"
                            ));
                        }
                    }

                    // Old and new are compared just to flag dropped items.
                    let mut standing_removed = Vec::new();
                    if entry.standing.trim().is_empty() {
                        entry.standing = prior_standing;
                    } else {
                        standing_removed = removed_standing(&prior_standing, &entry.standing);
                    }
                    let may_retry = !state.voluntary_retry_used &&
                        state.failed_requested_native.as_deref() == Some(state.window.native.as_str());
                    let advances = (self.rollover_budget.is_some() || may_retry) && self.advances_ledger(&entry)?;
                    let id = format!(
                        "bridge-ledger-{}",
                        auth::random_secret().map_err(|e| e.to_string())?
                    );
                    let status = match entry.status.as_str() {
                        "in_progress" => "active",
                        "superseded" => "revoked",
                        s => s,
                    };
                    let content = serde_json::to_string_pretty(&entry).map_err(|e| e.to_string())?;
                    let note = LedgerNoteEntry {
                        id: id.clone(),
                        kind: if entry.text.trim_start().starts_with("Decision:") {
                            "decision"
                        } else {
                            "progress"
                        }
                        .into(),
                        task_key: Some(entry.task_id.clone()),
                        status: Some(status.into()),
                        content,
                        evidence_seq: entry.evidence.first().copied(),
                        is_pinned: false,
                    };
                    if let Some(actor) = &reg.actor {
                        actor.upgrade().ok_or("No session actor")?.record_note(note).await.map_err(|e| e.to_string())?;
                    } else if self.is_automatic() && reg.is_subagent && !self.catalog.is_empty() {
                        // Standalone AGY children have their own stream but no in-memory tower.
                        harness_runtime::rewind::execute_store_record_note(&self.store,
                            &harness_types::SessionId::new(&self.session), &note).map_err(|e| e.to_string())?;
                    } else { return Err("No session actor".into()); }
                    let seq = self.event(
                        "context.bridge_ledger",
                        json!({"note_id":id,"native":state.window.native,"task_id":entry.task_id}),
                    )?;
                    // Same test plan_auto_handoff applies at turn end: a wake that
                    // would be dropped there must not be promised here.
                    let requested = armed;
                    let armed = armed && self.level(state.window.tokens) != 0;
                    state.continue_after_turn = armed;
                    // Only a durable, meaningful change can re-arm an explicit retry.
                    // A duplicate note or a failed write must not create a retry loop.
                    if advances && may_retry {
                        state.voluntary_retry_used = true;
                        state.failed_requested_native = None;
                    }
                    if self.rollover_budget.is_some() && advances && !state.window.progressed {
                        state.window.progressed = true;
                        self.persist(&state.window)?;
                    }
                    let mut result = json!({"recorded":true,"seq":seq,"note_id":id});
                    if add {
                        result["stored_bytes"] = json!({
                            "text": format!("{}/{TEXT_MAX_BYTES}", entry.text.len()),
                            "work_style": format!("{}/{NEXT_STEP_MAX_BYTES}", entry.work_style.len()),
                            "standing": format!("{}/{STANDING_MAX_BYTES}", entry.standing.len()),
                        });
                    }
                    if !standing_removed.is_empty() {
                        result["standing_removed"] = json!(standing_removed);
                        result["standing_note"] = json!("Items from your previous standing are missing from the new value. If this was not intentional, rewrite standing with them restored.");
                    }
                    if armed {
                        result["continue_after_turn_requested"] = json!(true);
                    } else if requested {
                        result["continue_after_turn_requested"] = json!(false);
                        result["continue_after_turn_note"] = json!("Not armed: context is not high, so no automatic continuation will follow this turn. Keep working on next_step in this turn; do not stop early.");
                    } else if entry.status == "in_progress" {
                        if let Some(hint) = self.cost_advice(&mut state) { result["cost_hint"] = json!(hint); }
                    }
                    Ok(result)
                }.await;
                if result.is_err() {
                    state.batch_ledger_failed = true;
                }
                result
            }
            "ledger_read" => {
                let task = input["task_id"].as_str();
                Ok(json!({"entries":self.entries(task)?}))
            }
            "history" => self.history(&input),
            MISTAKE_TOOL if reg.mistake_trial_allowed(self.mistake_trial()) => {
                self.record_mistake_with_actor(reg, input).await
            }
            _ => Err("Unsupported context tool".into()),
        }
    }
}

fn required<'a>(args: &'a Value, key: &str, max: usize) -> Result<&'a str, String> {
    args[key]
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= max)
        .ok_or_else(|| format!("Invalid or missing {key}"))
}
