//! From the request to the running task: the program, the previous turn, the agent file and the input.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use harness_types::ProviderError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use super::super::super::{
    agent_name_for_session, build_agent_markdown, build_turn_settings, default_harness_tools,
    ensure_harness_mcp_registered_with, format_interrupted_resume_prefix, resolve_agy_bin, without_browser,
    write_owned_session_agent,
};
use super::super::{ActiveAgyTurn, ActiveResident};
use super::{timed_out, Launch, RunningTurn, Turn, TurnRequest, REAP_LIMIT};
use crate::bridge_turn::{TurnControl, TurnEvents, TurnSignals};
use crate::{AgyMcpSessionEnv, BackendStream};

/// What `agy --version` said, and for which state of the program file. Asking starts a process.
#[derive(Default)]
pub(in crate::agy_bridge) struct KnownVersion(Mutex<Option<(Option<SystemTime>, String)>>);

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

/// A turn that has not started yet, with what only the start needs.
pub(super) struct TurnStart {
    pub(super) turn: Turn,
    pub(super) request: TurnRequest,
    pub(super) known_version: Arc<KnownVersion>,
    pub(super) concurrency: Arc<Semaphore>,
    pub(super) disabled_residents: Arc<Mutex<HashSet<String>>>,
}

impl TurnStart {
    pub(super) async fn run(self) -> Result<BackendStream, ProviderError> {
        let version = self.prepare_program().await?;
        if self.turn.model_id.trim().is_empty() {
            return Err(ProviderError::Protocol { message: "agy-bridge requires explicit model_id".to_owned() });
        }
        self.end_previous_turn().await?;
        let permit = self.permit().await?;
        let agent_name = agent_name_for_session(&self.turn.session_id);
        let settings = self.write_agent(&agent_name)?;
        let prompt = self.prompt();
        let launch = Launch {
            bin: resolve_agy_bin(self.turn.config.agy_bin.as_deref()),
            version,
            agent_name,
            cwd: PathBuf::from(&self.request.workspace_root),
            settings,
            env: child_env(self.turn.mcp.as_ref()),
        };
        let (signals, retire) = self.register();
        let (events, stream) = TurnEvents::channel();
        let running = RunningTurn {
            _tools: self.turn.tool_cancel.clone().drop_guard(),
            turn: self.turn,
            launch,
            prompt,
            retire,
            _permit: permit,
            signals,
            events,
        };
        tokio::spawn(running.run());
        Ok(stream)
    }

    /// Asks for the version of the program and makes sure that it knows our MCP server.
    async fn prepare_program(&self) -> Result<String, ProviderError> {
        let (config, runner) = (self.turn.config.clone(), Arc::clone(&self.turn.runner));
        let known_version = Arc::clone(&self.known_version);
        let work = tokio::task::spawn_blocking(move || {
            let bin = resolve_agy_bin(config.agy_bin.as_deref());
            let version = known_version.of(&bin, || runner.version(&bin))?;
            if let (true, Some(file), Some(script)) =
                (config.auto_register_mcp, config.mcp_config_path.as_deref(), config.mcp_server_script.as_deref())
            {
                ensure_harness_mcp_registered_with(file, script, |path| runner.mcp_add(&bin, path))?;
            }
            Ok(version)
        });
        tokio::select! {
            _ = self.turn.cancel.cancelled() => Err(ProviderError::Cancelled),
            done = timeout(self.turn.config.startup_timeout, work) => done
                .map_err(|_| timed_out("initialization deadline exceeded"))?
                .map_err(|error| ProviderError::Transport { message: error.to_string(), retryable: true })?,
        }
    }

    async fn end_previous_turn(&self) -> Result<(), ProviderError> {
        let previous = {
            let turns = self.turn.active_turns.lock().expect("active_turns");
            turns.get(&self.turn.session_id).map(|active| active.control.clone())
        };
        let Some(previous) = previous else { return Ok(()) };
        tokio::select! {
            _ = self.turn.cancel.cancelled() => Err(ProviderError::Cancelled),
            _ = previous.supersede(self.turn.config.tool_grace_period + REAP_LIMIT) => Ok(()),
        }
    }

    async fn permit(&self) -> Result<OwnedSemaphorePermit, ProviderError> {
        tokio::select! {
            _ = self.turn.cancel.cancelled() => Err(ProviderError::Cancelled),
            permit = timeout(self.turn.config.startup_timeout, Arc::clone(&self.concurrency).acquire_owned()) => permit
                .map_err(|_| timed_out("concurrency wait deadline exceeded"))?
                .map_err(|_| ProviderError::Protocol { message: "agy concurrency semaphore closed".into() }),
        }
    }

    /// Writes the agent file of the session and returns the settings that go with it.
    fn write_agent(&self, agent_name: &str) -> Result<String, ProviderError> {
        let (turn, config) = (&self.turn, &self.turn.config);
        let default_tools;
        let tools = match &turn.mcp {
            Some(mcp) => mcp.tool_definitions.as_ref(),
            None => {
                default_tools = default_harness_tools();
                &default_tools
            }
        };
        if let Some(dir) = config.agents_dir.as_deref() {
            let TurnRequest { system_layers, workspace_root, .. } = &self.request;
            let signatures_only = turn.mcp.as_ref().is_some_and(|mcp| mcp.signatures_only);
            let agent = build_agent_markdown(agent_name, system_layers, workspace_root, tools, signatures_only);
            write_owned_session_agent(dir, &turn.session_id, &agent, config.agent_owner.as_deref())?;
        }
        let mut rules = config.extra_allow_rules.clone();
        for rule in &turn.session.lock().expect("session_state").extra_allow_rules {
            if !rules.contains(rule) {
                rules.push(rule.clone());
            }
        }
        Ok(build_turn_settings(tools, &rules))
    }

    /// The prompt, with a hint in front when the last turn was cut off.
    fn prompt(&self) -> String {
        let mut session = self.turn.session.lock().expect("session_state");
        if !std::mem::take(&mut session.was_interrupted) {
            return self.request.user_prompt.clone();
        }
        let tool = session.last_active_tool.take();
        format_interrupted_resume_prefix(tool.as_deref(), &self.request.user_prompt)
    }

    /// Makes the turn known to the bridge, so that others can stop it.
    fn register(&self) -> (TurnSignals, Option<Arc<AtomicBool>>) {
        let turn = &self.turn;
        if let Some(hand_out) = turn.mcp.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
            hand_out(turn.tool_cancel.clone());
        }
        let (control, signals) = TurnControl::new(&turn.run_id);
        let mut turns = turn.active_turns.lock().expect("active_turns");
        // Read under the lock of the turns: a change of the setting either comes before it or finds this turn.
        let disabled = self.disabled_residents.lock().expect("disabled_residents").contains(&turn.session_id);
        let retire = (self.request.resident && !disabled).then(|| Arc::new(AtomicBool::new(false)));
        let resident = retire.clone().map(|retire| ActiveResident { cancel: turn.cancel.clone(), retire });
        turns.insert(turn.session_id.clone(), ActiveAgyTurn { control, resident });
        (signals, retire)
    }
}

fn child_env(mcp: Option<&AgyMcpSessionEnv>) -> Vec<(String, String)> {
    let mut env = Vec::from_iter(without_browser());
    if let Some(mcp) = mcp {
        env.push(("HARNESS_MCP_ENDPOINT".to_owned(), mcp.endpoint.clone()));
        env.push(("HARNESS_MCP_TOKEN".to_owned(), mcp.token.clone()));
        env.extend(mcp.catalog_id.iter().map(|id| ("HARNESS_MCP_CATALOG".to_owned(), id.clone())));
    }
    env
}
