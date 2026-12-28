//! Shared task ledger and Claude SDK window policy. Only the bridge
//! holding the turn nonce can prepare or commit a native switch.
use super::*;
use crate::{replay::Dispatcher, runtime_bridge::commit_event};
use harness_context::LedgerNoteEntry;
use harness_context::STANDING_LABEL;
use harness_runtime::rewind::{BridgeFirstRequestMetrics, NativeHandoffCommit};
use harness_runtime::{WindowBoundary, WindowVerdict};
use harness_store::Store;
use harness_types::{features::ContextThresholds, handoff_prompt::HANDOFF_PROMPT, WindowMode};
use serde::Serialize;

const ACTION: &str = "context.bridge_action";
const FALLBACK_LIMIT: u64 = 256_000;
const DEFAULT_GROWTH_TOKENS: u64 = 60_000;
mod anchors;
mod auto_wake;
mod bind;
pub(crate) mod experience;
mod handoff;
mod history;
mod ledger;
mod programs;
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
pub(super) use ledger::MISTAKE_TOOL;
pub(crate) use ledger::{ledger_evidence, ledger_text};
pub(crate) use schema::tool;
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
    /// Child: progress in this window and stalled windows before it.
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
    /// A child ended its turn in expectation of a new window, and this is why none came.
    #[serde(default)]
    unfinished: Option<String>,
    /// The messages that came too late for the model to read them in this turn.
    #[serde(default)]
    unread: Vec<String>,
    degraded: bool,
}

/// Who changes the window of a session.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowKind {
    /// The Claude SDK does, after the model has asked for it.
    ClaudeSdk,
    /// The actor does, between two steps of a turn: it runs the tools of a native API, or it ends the step of a client
    /// that runs them by itself (AGY).
    ApiInTurn,
    /// The actor does, between two turns: the settings keep a turn in its window. Only a full window, or a request that the
    /// provider refuses, still changes it before.
    BetweenTurns,
}

#[derive(Clone)]
pub(crate) struct WindowTurn {
    pub(super) catalog: String,
    pub(super) nonce: String,
    session: String,
    run: String,
    backend: String,
    route: Option<(String, String)>,
    after_turn: Option<AutoHandoff>,
    mistake_trial: bool,
    /// Numbered notes take the place of the `work_style` paragraph.
    numbered_experience: bool,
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
    budget_exhausted: Arc<AtomicBool>,
    exhausted_rollovers: Arc<AtomicU64>,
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
    #[serde(default)]
    numbered_experience: bool,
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
            numbered_experience: self.numbered_experience,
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
            numbered_experience: saved.numbered_experience,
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
            budget_exhausted: Arc::new(saved.budget_exhausted.into()),
            exhausted_rollovers: Arc::new(saved.exhausted_rollovers.into()),
            state: Arc::new(tokio::sync::Mutex::new(saved.state)),
        }
    }
}

fn default_growth_tokens() -> u64 {
    DEFAULT_GROWTH_TOKENS
}

fn configured_thresholds() -> ContextThresholds {
    let mut limits = harness_types::features::ContextLimits::default();
    if let Some(thresholds) =
        setting("HARNESS_HANDOFF_THRESHOLDS").and_then(|v| serde_json::from_str::<ContextThresholds>(&v).ok())
    {
        let mut proposed = limits.clone();
        proposed.thresholds = thresholds;
        if proposed.validate().is_ok() {
            limits = proposed;
        }
    }
    limits.thresholds
}

/// A variable of the environment that steers the windows of every channel.
fn setting(name: &str) -> Option<String> {
    setting_from(name, |name| std::env::var(name).ok())
}

/// The names began with HARNESS_CLAUDE_ while only Claude Code changed its windows this way. They still work.
fn setting_from(name: &str, read: impl Fn(&str) -> Option<String>) -> Option<String> {
    read(name).or_else(|| read(&name.replacen("HARNESS_", "HARNESS_CLAUDE_", 1)))
}

fn number(name: &str, default: u64) -> u64 {
    setting(name).and_then(|v| v.parse().ok()).unwrap_or(default)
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
            numbered_experience: false,
            store,
            dispatcher,
            limit: limit.unwrap_or(FALLBACK_LIMIT).max(1),
            thresholds: configured_thresholds(),
            cooldown: 0,
            cooldown_tokens: 0,
            cost_hint_tokens: 0,
            rollover_budget: None,
            in_turn: false,
            child: false,
            budget_exhausted: Arc::new(false.into()),
            exhausted_rollovers: Arc::new(0.into()),
            state: Arc::new(tokio::sync::Mutex::new(state)),
        }
    }

    pub(super) fn kind(&self) -> WindowKind {
        match (self.in_turn, self.backend.as_str()) {
            (true, _) => WindowKind::ApiInTurn,
            (false, "automatic") => WindowKind::BetweenTurns,
            (false, _) => WindowKind::ClaudeSdk,
        }
    }

    pub(super) fn api_run(&self, run: &str) -> bool {
        self.run == run
    }

    pub(super) fn run(&self) -> &str {
        &self.run
    }

    pub(super) fn same_api_turn(&self, next: &Self) -> bool {
        self.run == next.run
            && self.limit == next.limit
            && self.mistake_trial == next.mistake_trial
            && self.numbered_experience == next.numbered_experience
            && self.route == next.route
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
        let limit = number("HARNESS_HANDOFF_LIMIT_TOKENS", limit.unwrap_or(FALLBACK_LIMIT)).max(1);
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
            numbered_experience: false,
            store,
            dispatcher,
            limit,
            thresholds: configured_thresholds(),
            in_turn: false,
            child: false,
            cooldown: number("HARNESS_HANDOFF_COOLDOWN_REQUESTS", 30),
            cooldown_tokens: number("HARNESS_HANDOFF_COOLDOWN_TOKENS", DEFAULT_GROWTH_TOKENS),
            // Opt-in experiment, independent of the mandatory context safety limits.
            cost_hint_tokens: number("HARNESS_HANDOFF_COST_HINT_TOKENS", 0),
            rollover_budget: None,
            budget_exhausted: Arc::new(false.into()),
            exhausted_rollovers: Arc::new(0.into()),
            state: Arc::new(tokio::sync::Mutex::new(State { window, ..State::default() })),
        })
    }

    /// Give a native API window the same thresholds, cooldown and window state as a Claude one.
    pub(crate) fn with_in_turn(mut self, features: Option<&harness_types::HarnessFeatures>, child: bool) -> Self {
        self.in_turn = true;
        self.child = child;
        if let Some(features) = features {
            self = self.with_features(features);
        }
        self.cooldown = number("HARNESS_HANDOFF_COOLDOWN_REQUESTS", 30);
        self.cooldown_tokens = number("HARNESS_HANDOFF_COOLDOWN_TOKENS", DEFAULT_GROWTH_TOKENS);
        self.cost_hint_tokens = number("HARNESS_HANDOFF_COST_HINT_TOKENS", 0);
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

    /// Keeps the counters when the controller is rebuilt within one turn, for example for a new limit of the model, and
    /// what the turn was started for.
    pub(super) fn inherit(mut self, previous: &Self) -> Self {
        self.state = Arc::clone(&previous.state);
        self.after_turn = self.after_turn.or_else(|| previous.after_turn.clone());
        self
    }

    /// The settings of the session for a turn that can go on in a new window.
    pub(crate) fn with_features(mut self, features: &harness_types::HarnessFeatures) -> Self {
        self.numbered_experience = features.numbered_experience;
        self.with_thresholds(features)
    }

    /// The settings of the session for a turn that keeps its window. The next window begins with the summary of the actor,
    /// and that has no place for numbered notes. Configured thresholds win over the defaults and the environment.
    pub(crate) fn with_thresholds(mut self, features: &harness_types::HarnessFeatures) -> Self {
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

    /// Changes when the model gets a new window.
    pub(super) async fn window_id(&self) -> String {
        let state = self.state.lock().await;
        format!("{}/{}", state.window.native, state.rollovers)
    }

    pub(crate) async fn bridge_options(&self, endpoint: &str, native: Option<&str>) -> Value {
        let mut options = json!({"catalog_id":self.catalog,"endpoint":endpoint.replace("/mcp/tool","/mcp/window"),"nonce":self.nonce,
            "after_turn":self.after_turn.as_ref().is_some_and(|wake| !wake.by_actor),"on_resume":self.rollover_budget.is_some()});
        if let Some(native) = native.filter(|_| self.rollover_budget.is_some()) {
            if let Some(tokens) = self.resume_input_tokens(&self.state.lock().await.window, native).ok().flatten() {
                options["resume_input_tokens"] = json!(tokens);
            }
        }
        options
    }

    /// Where a window belongs. The page shows the advice of an API window. The one of a Claude window is for the model.
    pub(crate) fn source(&self) -> &'static str {
        if self.kind() == WindowKind::ApiInTurn {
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
        if self.kind() != WindowKind::ClaudeSdk {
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
        let (turn, name, result) = (self.clone(), name.to_owned(), result.clone());
        off_thread(move || turn.record_tool(&name, input, &result, detached)).await
    }

    fn record_tool(&self, name: &str, input: Value, result: &ToolExecResult, detached: bool) -> Vec<String> {
        let mut state = self.state.blocking_lock();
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
            let mut action = json!({"name":name,"input":input,"output":result.output,"is_error":result.is_error,"mutated":result.applied_file_changes>0 || detached,
                "images":result.images,"output_refs":image_refs});
            if result.changes_noted {
                action["noted"] = json!(true);
            }
            match self.event(ACTION, action) {
                Ok(seq) => lines.push(format!("[#{seq}]")),
                Err(err) => lines.push(format!("History record unavailable: {err}")),
            }
        }
        if self.kind() == WindowKind::ApiInTurn {
            self.refresh_api(window);
        }
        let level = self.level(window.tokens);
        if self.kind() == WindowKind::BetweenTurns {
            // The model cannot ask for a window here. It only hears how full this one is.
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
        lines.extend(ledger_task.and_then(|task| self.open_tasks_beside(&task)));
        lines
    }

    /// The other tasks that are still open, for the answer to a ledger entry.
    fn open_tasks_beside(&self, task: &str) -> Option<String> {
        crate::runtime_bridge::ledger_nudge::receipt(&self.store, &self.session, task, auth::now_ms()).unwrap_or_else(
            |error| {
                eprintln!("ledger receipt unavailable: {error}");
                None
            },
        )
    }

    pub(super) async fn execute(&self, reg: &SessionMcpRegistration, name: &str, input: Value) -> ToolExecResult {
        let read_history = name == "history" && input["action"] == "read";
        let result = self.execute_tool(reg, name, input).await;
        match result {
            Ok(value) => {
                let mut result = ToolExecResult::ok_readonly(serde_json::to_string_pretty(&value).unwrap_or_default());
                if read_history {
                    result.images = images_of_record(&value);
                }
                result
            }
            Err(error) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error) },
        }
    }

    async fn execute_tool(&self, reg: &SessionMcpRegistration, name: &str, input: Value) -> Result<Value, String> {
        let mut state = self.state.lock().await;
        if state.degraded || reg.turn_cancel.lock().expect("turn_cancel").is_cancelled() {
            return Err(if self.kind() != WindowKind::ClaudeSdk {
                "No active context window"
            } else {
                "No active Claude SDK window"
            }
            .into());
        }
        if matches!(name, "history" | "ledger_read") {
            // Both only read the store. A long search must not hold up what the other tools of the turn record here.
            drop(state);
            let history = self.history();
            let (search, numbered) = (name == "history", self.numbered_experience);
            return tokio::task::spawn_blocking(move || {
                if search {
                    return history.answer(&input);
                }
                read_ledger(&history.store, &history.session, &input, numbered)
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        if self.kind() == WindowKind::ApiInTurn {
            self.refresh_api(&mut state.window);
        }
        match name {
            "context" => self.context_tool(&mut state, &input),
            "ledger_append" => {
                let task = input["task_id"].as_str().map(|id| id.chars().take(TASK_ID_MAX_BYTES).collect::<String>());
                let result = self.append_entry(reg, &mut state, input).await;
                if let Err(error) = &result {
                    state.batch_ledger_failed = true;
                    // Limits that are too tight show only here: the model shortens its notes and says nothing.
                    if let Err(e) = self.event("context.bridge_ledger_refused", json!({"task_id":task,"error":error})) {
                        eprintln!("a refused ledger entry is not in the event log: {e}");
                    }
                }
                result
            }
            MISTAKE_TOOL if reg.mistake_trial_allowed(self.mistake_trial()) => {
                self.record_mistake_with_actor(reg, input).await
            }
            _ => Err("Unsupported context tool".into()),
        }
    }
}

/// The images of the record that the history tool was asked to read.
pub(crate) fn images_of_record(answer: &Value) -> Vec<harness_types::ToolImage> {
    let record = &answer["records"][0];
    if record["kind"] != ACTION {
        return Vec::new();
    }
    serde_json::from_value(record["original"]["images"].clone()).unwrap_or_default()
}

fn required<'a>(args: &'a Value, key: &str, max: usize) -> Result<&'a str, String> {
    args[key]
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= max)
        .ok_or_else(|| format!("Invalid or missing {key}"))
}
