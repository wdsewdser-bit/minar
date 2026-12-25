//! One turn from its start to its last event.

mod print;
mod setup;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use harness_types::{BackendEvent, ProviderError};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::super::resident_stream::{kill_and_remove_resident, run_resident_turn_attempt, Residents};
use super::super::{bucket_for_model, build_turn_argv, AgySessionState, ResidentTurnOutcome};
use super::keepalive::AgyLaunch;
use super::{ActiveAgyTurn, AgyBridge};
use crate::agy_usage::UsageProbe;
use crate::bridge_turn::{TurnEvents, TurnSignals};
use crate::{
    AgyBridgeConfig, AgyCommandRunner, AgyMcpSessionEnv, AgyQuotaSnapshot, AgyTurnOptions, BackendStream, BoxFuture,
};

pub(super) use print::REAP_LIMIT;
pub(super) use setup::KnownVersion;

/// A turn and what it needs from the bridge until its last event.
struct Turn {
    session_id: String,
    run_id: String,
    model_id: String,
    /// Reports the usage of each step apart from the total of the turn.
    scoped_usage: bool,
    mcp: Option<AgyMcpSessionEnv>,
    cancel: CancellationToken,
    /// Stops the tools that run on the host for this turn.
    tool_cancel: CancellationToken,
    config: AgyBridgeConfig,
    runner: Arc<dyn AgyCommandRunner>,
    usage_probe: Arc<UsageProbe>,
    session: Arc<Mutex<AgySessionState>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveAgyTurn>>>,
    residents: Residents,
    live_pids: Arc<Mutex<HashSet<u32>>>,
    keepalive_launches: Arc<Mutex<HashMap<String, AgyLaunch>>>,
}

impl Turn {
    fn conversation(&self) -> Option<String> {
        self.session.lock().expect("session_state").conversation_id.clone()
    }

    fn interrupted(&self, last_tool: Option<String>) {
        self.session.lock().expect("session_state").interrupted(last_tool);
    }

    fn stop_tools(&self) {
        self.tool_cancel.cancel();
        if let Some(cancel) = self.mcp.as_ref().and_then(|mcp| mcp.tool_cancel.as_ref()) {
            cancel.cancel();
        }
    }
}

/// How the program is started for a turn.
struct Launch {
    bin: PathBuf,
    version: String,
    agent_name: String,
    cwd: PathBuf,
    settings: String,
    env: Vec<(String, String)>,
}

/// The task of a turn.
struct RunningTurn {
    turn: Turn,
    launch: Launch,
    prompt: String,
    /// Set for a turn in the resident process: whether that process ends together with the turn.
    retire: Option<Arc<AtomicBool>>,
    _tools: DropGuard,
    // In this order: whoever sees the end of the stream also sees that the turn is over and has room for the next one.
    _permit: OwnedSemaphorePermit,
    signals: TurnSignals,
    events: TurnEvents,
}

/// A turn that ended because of a rate limit.
struct RateLimited {
    message: String,
    /// A tool ran. The same prompt once more would repeat what it did.
    had_side_effects: bool,
    last_tool: Option<String>,
    usage: Option<BackendEvent>,
    killed: bool,
}

impl RunningTurn {
    async fn run(mut self) {
        let print = match self.retire.clone() {
            Some(retire) => self.run_resident(&retire).await,
            None => {
                kill_and_remove_resident(&self.turn.residents, &self.turn.session_id);
                true
            }
        };
        if print {
            self.run_print().await;
        }
    }

    /// Runs the turn in the resident process. True when that was not possible and nothing has been sent yet.
    async fn run_resident(&mut self, retire: &AtomicBool) -> bool {
        let (turn, launch) = (&self.turn, &self.launch);
        let conversation = turn.conversation();
        if let Ok(args) = self.args(conversation.as_deref()) {
            self.remember_launch(args);
        }
        let outcome = run_resident_turn_attempt(
            &turn.config,
            &turn.runner,
            &turn.residents,
            &turn.session,
            &turn.session_id,
            &turn.model_id,
            &launch.agent_name,
            &launch.version,
            &launch.cwd,
            &launch.settings,
            &launch.env,
            &turn.mcp,
            &self.prompt,
            conversation,
            &turn.tool_cancel,
            &turn.cancel,
            &mut self.signals,
            retire,
            &self.events,
        )
        .await;
        match outcome {
            ResidentTurnOutcome::Completed | ResidentTurnOutcome::Cancelled => {}
            ResidentTurnOutcome::RateLimited { message, had_side_effects, last_tool } => {
                let quota = self.turn.usage_probe.query().await.ok();
                let limited = RateLimited { message, had_side_effects, last_tool, usage: None, killed: false };
                self.fail_rate_limited(limited, quota.as_ref());
            }
            ResidentTurnOutcome::FallbackToPrint(reason) => {
                eprintln!("warning: [agy_resident] session={} falling back to -p mode: {reason}", self.turn.session_id);
                self.events
                    .warn(format!("AGY_RESIDENT_FALLBACK: 常驻交互模式尚未投递消息（{reason}），回退至 -p 单次模式"));
                return true;
            }
            ResidentTurnOutcome::FailedAfterDispatch(reason) => self.events.fail(ProviderError::Transport {
                message: format!("AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{reason}）"),
                retryable: false,
            }),
        }
        false
    }

    fn args(&self, conversation: Option<&str>) -> Result<Vec<String>, ProviderError> {
        build_turn_argv(&self.turn.model_id, &self.launch.agent_name, conversation, &self.launch.settings)
    }

    /// Keeps what a request needs that only keeps the cache of this conversation warm.
    fn remember_launch(&self, args: Vec<String>) {
        let Launch { cwd, env, version, .. } = &self.launch;
        let launch = AgyLaunch { args, cwd: cwd.clone(), env: env.clone(), version: version.clone() };
        let mut launches = self.turn.keepalive_launches.lock().expect("keepalive launches");
        launches.insert(self.turn.session_id.clone(), launch);
    }

    fn fail_rate_limited(&self, limited: RateLimited, quota: Option<&AgyQuotaSnapshot>) {
        let model = &self.turn.model_id;
        let reset_time = quota.and_then(|quota| quota.bucket_for_model(model).usable_again_at().map(str::to_owned));
        let hint = if limited.had_side_effects && !limited.killed {
            let tool = limited.last_tool.clone().unwrap_or_else(|| "无".to_owned());
            self.turn.interrupted(limited.last_tool);
            format!(
                "；本回合已执行工具步骤（最后活跃工具 {tool}），未自动重放原任务，下一回合将按「上一回合被中断」续接"
            )
        } else {
            String::new()
        };
        self.events.send_all(limited.usage.map(Ok));
        self.events.fail(ProviderError::RateLimited {
            message: format!(
                "RESOURCE_EXHAUSTED for {} (reset_time={reset_time:?}): {}{hint}",
                bucket_for_model(model).as_str(),
                limited.message
            ),
            retry_after_ms: None,
        });
    }
}

/// Makes room for the next turn, unless that has already taken the place of this one.
impl Drop for RunningTurn {
    fn drop(&mut self) {
        let Turn { session_id, run_id, active_turns, residents, .. } = &self.turn;
        // After a panic in the turn a second one would end the whole program.
        let mut turns = active_turns.lock().unwrap_or_else(PoisonError::into_inner);
        if turns.get(session_id).is_some_and(|active| active.control.run_id() == run_id) {
            if self.retire.as_ref().is_some_and(|retire| retire.load(Ordering::Acquire)) {
                kill_and_remove_resident(residents, session_id);
            }
            turns.remove(session_id);
        }
    }
}

/// What the caller wants from the turn.
struct TurnRequest {
    workspace_root: String,
    system_layers: Vec<String>,
    user_prompt: String,
    resident: bool,
}

impl AgyBridge {
    /// Starts one turn as a single `-p` call.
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
        let options = AgyTurnOptions { mcp_env, resident: false };
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            options,
            cancel,
        )
    }

    /// Starts one turn. With `AgyTurnOptions::resident` in the resident process, which falls back to `-p` when it fails.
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
        let request = TurnRequest {
            workspace_root: workspace_root.into(),
            system_layers,
            user_prompt: user_prompt.into(),
            resident: options.resident,
        };
        self.start_turn(session_id.into(), run_id.into(), model_id.into(), request, options.mcp_env, cancel, false)
    }

    /// Runs the turn of a subagent, whose usage comes per step and as a total.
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
        let request = TurnRequest {
            workspace_root: workspace_root.into(),
            system_layers,
            user_prompt: user_prompt.into(),
            resident: false,
        };
        self.start_turn(session_id.into(), run_id.into(), model_id.into(), request, mcp_env, cancel, true)
    }

    fn start_turn(
        &self,
        session_id: String,
        run_id: String,
        model_id: String,
        request: TurnRequest,
        mcp: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
        scoped_usage: bool,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let session =
            self.ensure_session_state(&session_id, &model_id, &request.workspace_root, &request.system_layers);
        let turn = Turn {
            session_id,
            run_id,
            model_id,
            scoped_usage,
            mcp,
            cancel,
            tool_cancel: CancellationToken::new(),
            config: self.config.clone(),
            runner: Arc::clone(&self.runner),
            usage_probe: Arc::clone(&self.usage_probe),
            session,
            active_turns: Arc::clone(&self.active_turns),
            residents: Arc::clone(&self.resident_sessions),
            live_pids: Arc::clone(&self.live_pids),
            keepalive_launches: Arc::clone(&self.keepalive_launches),
        };
        let start = setup::TurnStart {
            turn,
            request,
            known_version: Arc::clone(&self.version),
            concurrency: Arc::clone(&self.concurrency),
            disabled_residents: Arc::clone(&self.disabled_residents),
        };
        Box::pin(start.run())
    }
}

/// The program did not do its part in time.
fn timed_out(what: &str) -> ProviderError {
    ProviderError::Transport { message: format!("AGY_TIMEOUT: {what}，可重试"), retryable: true }
}
