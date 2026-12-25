//! daemon.*: the servers that the sessions started.

use super::*;
use harness_tools::daemon::{DaemonLogsOptions, DaemonStartOptions, DaemonStatus};
use harness_tools::ToolsError;
use std::collections::HashSet;

fn daemon_status_to_json(status: &DaemonStatus, workspace_id: &str, session_id: Option<&str>) -> Value {
    let mut obj = json!({
        "daemon_id": status.daemon_id.as_str(),
        "workspace_id": workspace_id,
        "cmd": status.cmd,
        "state": status.state,
        "started_at_ms": status.started_at_ms,
    });
    if let Some(sid) = session_id {
        obj["session_id"] = json!(sid);
    }
    if let Some(pid) = status.pid {
        obj["pid"] = json!(pid);
    }
    if let Some(port) = status.port {
        obj["port"] = json!(port);
    }
    if let Some(code) = status.exit_code {
        obj["exit_code"] = json!(code);
    }
    obj
}

impl RuntimeService {
    /// `daemon.list` — list managed daemons across active sessions (optionally filtered by session/workspace).
    pub fn daemon_list(&self, params: Value) -> Result<Value> {
        let session_filter =
            params.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let workspace_filter =
            params.get("workspace_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);

        let targets: Vec<(String, String, Arc<Mutex<ToolGateway>>)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, st)| {
                    session_filter.as_deref().is_none_or(|f| f == sid.as_str())
                        && workspace_filter.as_deref().is_none_or(|w| w == st.workspace_id.as_str())
                })
                .map(|(sid, st)| (sid.clone(), st.workspace_id.clone(), Arc::clone(&st.session_tool_runner.gateway)))
                .collect()
        };

        let mut seen = HashSet::new();
        let mut daemons = Vec::new();
        for (sid, ws_id, gateway) in targets {
            let list = gateway.lock().expect("gateway").daemons().list();
            for st in list {
                let key = (ws_id.clone(), st.daemon_id.as_str().to_owned());
                if seen.insert(key) {
                    daemons.push(daemon_status_to_json(&st, &ws_id, Some(&sid)));
                }
            }
        }
        daemons.sort_by(|a, b| {
            b["started_at_ms"]
                .as_i64()
                .cmp(&a["started_at_ms"].as_i64())
                .then_with(|| a["daemon_id"].as_str().cmp(&b["daemon_id"].as_str()))
        });
        Ok(json!({ "daemons": daemons }))
    }

    /// `daemon.control` — start, stop, restart, or read logs of a managed workspace daemon.
    pub fn daemon_control(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = if params.get("command").is_some() {
            let c = parse_idempotent_command(device, "daemon.control", &params)?;
            if let Some(replayed) = lookup_dedupe(&self.store, &c)? {
                return Ok(replayed);
            }
            Some(c)
        } else {
            None
        };
        let daemon_id = params
            .get("daemon_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
            .ok_or_else(Error::invalid)?
            .to_owned();
        let action = params.get("action").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        if !matches!(action.as_str(), "start" | "stop" | "restart" | "logs") {
            return Err(Error::invalid());
        }
        let session_filter =
            params.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let workspace_filter =
            params.get("workspace_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);

        if let Some(ref sid) = session_filter {
            let _ = self.ensure_session(sid)?;
        }

        let target: Option<(String, String, Arc<Mutex<ToolGateway>>)> = {
            let map = self.sessions.lock().expect("sessions");
            if let Some(ref sid) = session_filter {
                map.get(sid)
                    .map(|st| (sid.clone(), st.workspace_id.clone(), Arc::clone(&st.session_tool_runner.gateway)))
            } else {
                // First look for an active session already owning this daemon_id.
                let mut owning = None;
                let mut ws_fallback = None;
                for (sid, st) in map.iter() {
                    if workspace_filter.as_deref().is_some_and(|w| w != st.workspace_id.as_str()) {
                        continue;
                    }
                    if ws_fallback.is_none() {
                        ws_fallback =
                            Some((sid.clone(), st.workspace_id.clone(), Arc::clone(&st.session_tool_runner.gateway)));
                    }
                    let has =
                        st.session_tool_runner.gateway.lock().expect("gateway").daemons().status(&daemon_id).is_ok();
                    if has {
                        owning =
                            Some((sid.clone(), st.workspace_id.clone(), Arc::clone(&st.session_tool_runner.gateway)));
                        break;
                    }
                }
                owning.or(ws_fallback)
            }
        };
        let (sid, ws_id, gateway) = target.ok_or_else(Error::not_found)?;

        let map_tools_err = |e: ToolsError| match e {
            ToolsError::DaemonNotFound { .. } => Error::not_found(),
            ToolsError::DaemonAlreadyRunning { .. } => Error::rpc(-32009, "DAEMON_ALREADY_RUNNING"),
            ToolsError::InvalidArgument(_) => Error::invalid(),
            ToolsError::PermissionDenied(_) => Error::forbidden(),
            _ => Error::internal(),
        };

        let result = match action.as_str() {
            "logs" => {
                let tail_lines = params
                    .get("tail_lines")
                    .or_else(|| params.get("lines"))
                    .and_then(Value::as_u64)
                    .map(|n| n.clamp(1, 2000) as usize);
                let logs = gateway
                    .lock()
                    .expect("gateway")
                    .daemons()
                    .logs(&daemon_id, DaemonLogsOptions { lines: tail_lines })
                    .map_err(map_tools_err)?;
                let lines: Vec<String> = logs.lines.into_iter().map(|l| l.text).collect();
                json!({
                    "daemon_id": logs.daemon_id.as_str(),
                    "lines": lines,
                    "truncated": logs.truncated,
                })
            }
            "start" => {
                let cmd_str = params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let status = gateway
                    .lock()
                    .expect("gateway")
                    .daemons()
                    .start(&daemon_id, cmd_str, DaemonStartOptions { cwd, ..Default::default() })
                    .map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            "stop" => {
                let status = gateway.lock().expect("gateway").daemons().stop(&daemon_id).map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            "restart" => {
                let gw = gateway.lock().expect("gateway");
                let existing = gw.daemons().status(&daemon_id).ok();
                let cmd_str = params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| existing.as_ref().map(|s| s.cmd.clone()))
                    .ok_or_else(Error::invalid)?;
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if existing.is_some() {
                    let _ = gw.daemons().stop(&daemon_id);
                }
                let status = gw
                    .daemons()
                    .start(&daemon_id, &cmd_str, DaemonStartOptions { cwd, ..Default::default() })
                    .map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            _ => unreachable!(),
        };

        if let Some(cmd) = cmd {
            let result_str = serde_json::to_string(&result)?;
            return Ok(self.store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                    return Ok(prev);
                }
                let gseq: u64 =
                    tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                        r.get(0)
                    })?;
                insert_dedupe_in_tx(tx, &cmd, gseq, &result_str)?;
                Ok(result)
            })?);
        }
        Ok(result)
    }
}
