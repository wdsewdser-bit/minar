//! The MCP server on loopback. The bridge processes call the tools of their session here (`bridge/mcp/harness-tools.mjs`), and
//! the windows of API sessions use its context tools. Tools run in the `SessionToolRunner` of the session.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use harness_providers::tool_activity::ToolActivity;
use harness_runtime::actor::{BoxFuture, SessionActorHandle, ToolExecResult, ToolRunner};
use harness_types::features::{
    bridge_tool_definitions, deploy_hot_tool_schema, effort_tool_schema, readonly_tool_allowed,
};
use harness_types::CallId;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::auth;

mod call;
mod catalog;
pub(crate) mod hot;
mod http;
pub(crate) mod jobs;
mod registration;
mod shown;
pub(crate) mod team;
#[cfg(test)]
pub(crate) mod tests;
mod turn;
pub(crate) mod window;

pub(crate) use call::command_summary;
use call::execute_mcp_tool;
pub use catalog::PinnedBridgeCatalog;
pub(crate) use catalog::{advertise_subagent_rollover_budget, CatalogOptions, DEFAULT_SUBAGENT_MAX_ROLLOVERS};
use catalog::{mcp_definition, BoundedCatalogs};
pub(crate) use hot::HotMcpSession;
use http::authorized_session;
#[cfg(test)]
use http::{handle_mcp_catalog, handle_mcp_tool};

type EffortHandler = Arc<dyn Fn(Value) -> BoxFuture<ToolExecResult> + Send + Sync>;

/// What the tools of a session may do.
#[derive(Clone, Copy)]
pub(crate) struct SessionAccess {
    pub(crate) browser_enabled: bool,
    /// No children, and no jobs that outlive the turn: the session is a child itself.
    pub(crate) disable_subagent: bool,
    /// The feature `enable_subagents` is off: no children and no team, but still background jobs.
    pub(crate) subagents_off: bool,
    pub(crate) skeletal_handoff: bool,
    pub(crate) keeper_bash_enabled: bool,
    pub(crate) is_subagent: bool,
    pub(crate) team_root: bool,
    pub(crate) team_child: bool,
    pub(crate) team_lead: bool,
}

impl Default for SessionAccess {
    fn default() -> Self {
        Self {
            browser_enabled: true,
            disable_subagent: false,
            subagents_off: false,
            skeletal_handoff: false,
            keeper_bash_enabled: false,
            is_subagent: false,
            team_root: false,
            team_child: false,
            team_lead: false,
        }
    }
}

#[derive(Clone)]
struct SessionMcpRegistration {
    session_id: String,
    effort_handler: Option<EffortHandler>,
    actor: Option<harness_runtime::actor::WeakSessionActorHandle>,
    window: Option<Arc<window::WindowTurn>>,
    api_window: Option<Arc<window::WindowTurn>>,
    image_store: Option<harness_store::Store>,
    vision: bool,
    /// The model reads a large text as pictures.
    text_pictures: Option<crate::text_picture::Reader>,
    /// The programs that the model writes are shown to it as pictures too.
    program_pictures: bool,
    handoff_pictures: Option<crate::text_picture::Reader>,
    handoff_lookup: bool,
    shown: Arc<Mutex<shown::Shown>>,
    team_dispatcher: Option<crate::Dispatcher>,
    team_job: Option<String>,
    /// For a program that has no other way to get news of its team between two requests.
    team_news: Option<Arc<team::TeamNews>>,
    token: String,
    scoped_token: Option<String>,
    workspace_root: PathBuf,
    tool_runner: Arc<dyn ToolRunner>,
    access: SessionAccess,
    catalogs: Arc<Mutex<BoundedCatalogs>>,
    turn_cancel: Arc<Mutex<CancellationToken>>,
    activity: ToolActivity,
    turn_jobs: Option<Arc<jobs::TurnJobs>>,
    completed: Arc<Mutex<Vec<(CallId, String, ToolExecResult)>>>,
    /// The failed calls in a row of the run. The client loops by itself, so the actor cannot count them.
    failures: Arc<Mutex<Option<harness_runtime::ToolFailureStreak>>>,
    hot_calls: Arc<Mutex<hot::Calls>>,
}

impl SessionMcpRegistration {
    fn input_control(&self) -> Option<&Arc<harness_runtime::TurnInputControl>> {
        self.turn_jobs.as_ref()?.input_control.as_ref()
    }

    fn window_access(&self) -> bool {
        self.access.is_subagent || self.tool_runner.readonly_tool_access().is_none()
    }

    fn automatic_window_access(&self) -> bool {
        // Delegations have their own rollover policy, independent of the parent's preset.
        (self.access.skeletal_handoff || self.access.is_subagent) && self.window_access()
    }

    fn mistake_trial_allowed(&self, opted_in: bool) -> bool {
        // Allowing dispatch does not turn the main executor into a child or team participant.
        opted_in
            && !self.access.is_subagent
            && !self.access.team_child
            && !self.access.team_lead
            && self.tool_runner.readonly_tool_access().is_none()
    }
}

struct BridgeMcpInner {
    sessions: Mutex<HashMap<String, SessionMcpRegistration>>,
    token_index: Mutex<HashMap<String, String>>,
    endpoint: Mutex<Option<String>>,
    server_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    hot_admission: Mutex<hot::Admission>,
    hot_deployer: Mutex<Option<hot::Deployer>>,
    start_lock: Mutex<()>,
    call_seq: AtomicU64,
    auto_after: std::time::Duration,
}

/// The server itself: it hands each call to the `ToolRunner` of the session the token belongs to.
#[derive(Clone)]
pub struct BridgeMcpServer {
    inner: Arc<BridgeMcpInner>,
}

impl Default for BridgeMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl BridgeMcpServer {
    pub fn new() -> Self {
        Self::with_auto_background(jobs::auto_background_after())
    }

    fn with_auto_background(auto_after: std::time::Duration) -> Self {
        Self {
            inner: Arc::new(BridgeMcpInner {
                sessions: Mutex::new(HashMap::new()),
                token_index: Mutex::new(HashMap::new()),
                endpoint: Mutex::new(None),
                server_task: Mutex::new(None),
                hot_admission: Mutex::new(hot::Admission::default()),
                hot_deployer: Mutex::new(None),
                start_lock: Mutex::new(()),
                call_seq: AtomicU64::new(1),
                auto_after,
            }),
        }
    }
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct McpToolRequest {
    #[serde(alias = "name")]
    tool: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    call_id: Option<String>,
}

type McpHttpReply = (StatusCode, Json<Value>);

/// Runs work on the database or on files away from the threads that serve all sessions.
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("the blocking half of a tool call")
}
