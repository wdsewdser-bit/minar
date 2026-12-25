//! The MCP server on loopback. The bridge processes call the tools of their session here (`bridge/mcp/harness-tools.mjs`), and
//! the windows of API sessions use its context tools. Tools run in the `SessionToolRunner` of the session.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use harness_providers::tool_activity::ToolActivity;
use harness_runtime::actor::{BoxFuture, SessionActorHandle, ToolExecResult, ToolRunner};
use harness_types::features::{bridge_tool_definitions, effort_tool_schema, readonly_tool_allowed};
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
pub(crate) mod team;
#[cfg(test)]
mod tests;
mod turn;
pub(crate) mod window;

pub(crate) use call::command_summary;
use call::execute_mcp_tool;
pub use catalog::PinnedBridgeCatalog;
pub(crate) use catalog::{advertise_subagent_rollover_budget, DEFAULT_SUBAGENT_MAX_ROLLOVERS};
use catalog::{mcp_definition, BoundedCatalogs};
pub(crate) use hot::HotMcpSession;
use http::authorized_session;
#[cfg(test)]
use http::{handle_mcp_catalog, handle_mcp_tool};

type EffortHandler = Arc<dyn Fn(Value) -> BoxFuture<ToolExecResult> + Send + Sync>;

#[derive(Clone)]
struct SessionMcpRegistration {
    session_id: String,
    effort_handler: Option<EffortHandler>,
    actor: Option<harness_runtime::actor::WeakSessionActorHandle>,
    window: Option<Arc<window::WindowTurn>>,
    api_window: Option<Arc<window::WindowTurn>>,
    image_store: Option<harness_store::Store>,
    vision: bool,
    team_root: bool,
    team_child: bool,
    team_lead: bool,
    team_dispatcher: Option<crate::Dispatcher>,
    team_job: Option<String>,
    token: String,
    scoped_token: Option<String>,
    workspace_root: PathBuf,
    tool_runner: Arc<dyn ToolRunner>,
    browser_enabled: bool,
    disable_subagent: bool,
    /// Session feature `enable_subagents=false`: no subagent/team tools (unlike `disable_subagent`, keeps native jobs).
    subagents_off: bool,
    skeletal_handoff: bool,
    keeper_bash_enabled: bool,
    is_subagent: bool,
    catalogs: Arc<Mutex<BoundedCatalogs>>,
    turn_cancel: Arc<Mutex<CancellationToken>>,
    activity: ToolActivity,
    turn_jobs: Option<Arc<jobs::TurnJobs>>,
    completed: Arc<Mutex<Vec<(CallId, String, ToolExecResult)>>>,
    hot_calls: Arc<Mutex<hot::Calls>>,
}

impl SessionMcpRegistration {
    fn window_access(&self) -> bool {
        self.is_subagent || self.tool_runner.readonly_tool_access().is_none()
    }

    fn automatic_window_access(&self) -> bool {
        // Delegations have their own rollover policy, independent of the parent's preset.
        (self.skeletal_handoff || self.is_subagent) && self.window_access()
    }

    fn mistake_trial_allowed(&self, opted_in: bool) -> bool {
        // Allowing dispatch does not turn the main executor into a child or team participant.
        opted_in
            && !self.is_subagent
            && !self.team_child
            && !self.team_lead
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
