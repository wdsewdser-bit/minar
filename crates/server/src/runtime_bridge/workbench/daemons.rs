//! daemon.list and daemon.control: the servers that the sessions started.

use super::*;
use harness_tools::daemon::{DaemonLogsOptions, DaemonStartOptions, DaemonStatus};
use harness_tools::ToolsError;
use std::collections::HashSet;

/// The tools of a running session. They own the servers that it started.
struct SessionTools {
    session_id: String,
    workspace_id: String,
    gateway: Arc<Mutex<ToolGateway>>,
}

impl SessionTools {
    fn describe(&self, status: &DaemonStatus) -> Value {
        let mut daemon = json!({
            "daemon_id": status.daemon_id.as_str(),
            "session_id": self.session_id,
            "workspace_id": self.workspace_id,
            "cmd": status.cmd,
            "state": status.state,
            "started_at_ms": status.started_at_ms,
        });
        if let Some(pid) = status.pid {
            daemon["pid"] = json!(pid);
        }
        if let Some(port) = status.port {
            daemon["port"] = json!(port);
        }
        if let Some(code) = status.exit_code {
            daemon["exit_code"] = json!(code);
        }
        daemon
    }
}

fn daemon_error(error: ToolsError) -> Error {
    match error {
        ToolsError::DaemonNotFound { .. } => Error::not_found(),
        ToolsError::DaemonAlreadyRunning { .. } => Error::rpc(-32009, "DAEMON_ALREADY_RUNNING"),
        ToolsError::InvalidArgument(_) => Error::invalid(),
        ToolsError::PermissionDenied(_) => Error::forbidden(),
        _ => Error::internal(),
    }
}

impl RuntimeService {
    /// The tools of the running sessions, all or those of one session or workspace. They are copied out of the
    /// map: a tool may keep its session busy for long, and waiting for it with the map locked stops every session.
    fn session_tools(&self, session: Option<&str>, workspace: Option<&str>) -> Vec<SessionTools> {
        let sessions = self.sessions.lock().expect("sessions");
        sessions
            .iter()
            .filter(|(sid, state)| {
                session.is_none_or(|only| only == sid.as_str())
                    && workspace.is_none_or(|only| only == state.workspace_id.as_str())
            })
            .map(|(sid, state)| SessionTools {
                session_id: sid.clone(),
                workspace_id: state.workspace_id.clone(),
                gateway: Arc::clone(&state.session_tool_runner.gateway),
            })
            .collect()
    }

    /// `daemon.list`: the servers of the running sessions, the newest first.
    pub fn daemon_list(&self, params: Value) -> Result<Value> {
        let mut seen = HashSet::new();
        let mut daemons = Vec::new();
        for tools in self.session_tools(text_param(&params, "session_id"), text_param(&params, "workspace_id")) {
            let running = tools.gateway.lock().expect("gateway").daemons().list();
            for status in running {
                if seen.insert((tools.workspace_id.clone(), status.daemon_id.as_str().to_owned())) {
                    daemons.push(tools.describe(&status));
                }
            }
        }
        daemons.sort_by(|a, b| {
            let newest_first = b["started_at_ms"].as_i64().cmp(&a["started_at_ms"].as_i64());
            newest_first.then_with(|| a["daemon_id"].as_str().cmp(&b["daemon_id"].as_str()))
        });
        Ok(json!({ "daemons": daemons }))
    }

    /// `daemon.control`: starts, stops or restarts a server, or reads its output.
    pub fn daemon_control(&self, device: &Device, params: Value) -> Result<Value> {
        self.once(device, "daemon.control", &params, || self.control_daemon(&params))
    }

    fn control_daemon(&self, params: &Value) -> Result<Value> {
        let id =
            params.get("daemon_id").and_then(Value::as_str).filter(|id| valid_id(id)).ok_or_else(Error::invalid)?;
        let action = params.get("action").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        if !matches!(action, "start" | "stop" | "restart" | "logs") {
            return Err(Error::invalid());
        }
        let tools = self.tools_with_daemon(id, params)?;
        let gateway = tools.gateway.lock().expect("gateway");
        let daemons = gateway.daemons();
        let command = text_param(params, "cmd");
        let options = DaemonStartOptions { cwd: text_param(params, "cwd").map(str::to_owned), ..Default::default() };
        let status = match action {
            "logs" => {
                let lines = params.get("tail_lines").or_else(|| params.get("lines")).and_then(Value::as_u64);
                let options = DaemonLogsOptions { lines: lines.map(|count| count.clamp(1, 2000) as usize) };
                let logs = daemons.logs(id, options).map_err(daemon_error)?;
                let lines: Vec<String> = logs.lines.into_iter().map(|line| line.text).collect();
                return Ok(json!({ "daemon_id": id, "lines": lines, "truncated": logs.truncated }));
            }
            "start" => daemons.start(id, command.ok_or_else(Error::invalid)?, options),
            "stop" => daemons.stop(id),
            _ => {
                let old = daemons.status(id).ok();
                let command = command.or(old.as_ref().map(|old| old.cmd.as_str())).ok_or_else(Error::invalid)?;
                if old.is_some() {
                    // A server that has ended by itself needs no stop.
                    let _ = daemons.stop(id);
                }
                daemons.start(id, command, options)
            }
        }
        .map_err(daemon_error)?;
        Ok(json!({ "daemon": tools.describe(&status), "ok": true }))
    }

    /// The tools that run the server. A new server goes to the named session, or to any one of the workspace.
    fn tools_with_daemon(&self, daemon_id: &str, params: &Value) -> Result<SessionTools> {
        let mut candidates = if let Some(session) = text_param(params, "session_id") {
            self.ensure_session(session)?;
            self.session_tools(Some(session), None)
        } else {
            self.session_tools(None, text_param(params, "workspace_id"))
        };
        let runs = |tools: &SessionTools| tools.gateway.lock().expect("gateway").daemons().status(daemon_id).is_ok();
        match candidates.iter().position(runs) {
            Some(owner) => Ok(candidates.swap_remove(owner)),
            None => candidates.pop().ok_or_else(Error::not_found),
        }
    }
}

#[cfg(test)]
mod tests;
