//! Daemons: programs that stay after the call that started them.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use super::ToolGateway;
use crate::daemon::{DaemonLogs, DaemonLogsOptions, DaemonManager, DaemonStartOptions, DaemonStatus};
use crate::exec::BashShell;
use crate::ToolsError;

impl ToolGateway {
    /// h.daemon_start: start a long-lived background daemon.
    pub fn daemon_start(&mut self, id: &str, cmd: &str, opts: DaemonStartOptions) -> Result<DaemonStatus, ToolsError> {
        self.daemons.start(id, cmd, opts)
    }

    /// h.daemon_logs: fetch trailing ring-buffer logs.
    pub fn daemon_logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        self.daemons.logs(id, opts)
    }

    /// h.daemon_stop: terminate daemon process tree.
    pub fn daemon_stop(&mut self, id: &str) -> Result<DaemonStatus, ToolsError> {
        self.daemons.stop(id)
    }

    /// List all managed daemons.
    pub fn daemon_list(&self) -> Vec<DaemonStatus> {
        self.daemons.list()
    }

    pub(super) fn daemon_call(daemons: &DaemonManager, name: &str, args: Value) -> Result<Value, ToolsError> {
        match name {
            "daemon_start" | "h.daemon_start" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                    cmd: String,
                    #[serde(default)]
                    cwd: Option<String>,
                    #[serde(default)]
                    shell: BashShell,
                    #[serde(default)]
                    max_log_lines: Option<usize>,
                    #[serde(default)]
                    port: Option<u16>,
                    #[serde(default)]
                    persist: bool,
                    ready_timeout_ms: Option<u64>,
                }
                let a: Args = serde_json::from_value(args)?;
                if a.ready_timeout_ms.is_some() && a.port.is_none() {
                    return Err(ToolsError::InvalidArgument("ready_timeout_ms requires port".into()));
                }
                let res = daemons.start(
                    &a.id,
                    &a.cmd,
                    DaemonStartOptions {
                        cwd: a.cwd,
                        shell: a.shell,
                        max_log_lines: a.max_log_lines,
                        port: a.port,
                        persist: a.persist,
                        ..DaemonStartOptions::default()
                    },
                )?;
                let mut reply = serde_json::to_value(&res)?;
                if let (Some(ms), Some(port)) = (a.ready_timeout_ms, a.port) {
                    reply["ready"] =
                        json!(Self::wait_daemon_ready(daemons, &a.id, port, Duration::from_millis(ms), || Ok(()))?);
                }
                if res.job_id.is_some() {
                    reply["wait_hint"] = serde_json::json!("If the top-level job tool is available, use action=wait with this job_id to await this launch. Read logs with h.daemon_logs.");
                }
                Ok(reply)
            }
            "daemon_logs" | "h.daemon_logs" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                    #[serde(default)]
                    lines: Option<usize>,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = daemons.logs(&a.id, DaemonLogsOptions { lines: a.lines })?;
                Ok(serde_json::to_value(res)?)
            }
            "daemon_stop" | "h.daemon_stop" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = daemons.stop(&a.id)?;
                Ok(serde_json::to_value(res)?)
            }
            _ => Err(ToolsError::InvalidArgument("not a daemon tool".into())),
        }
    }

    pub fn keeper_daemon_ready(
        gateway: &Mutex<Self>,
        id: &str,
        port: u16,
        timeout: Duration,
        checkpoint: impl FnMut() -> Result<(), ToolsError>,
    ) -> Result<bool, ToolsError> {
        let daemons = gateway.lock().unwrap().daemons.clone();
        Self::wait_daemon_ready(&daemons, id, port, timeout, checkpoint)
    }

    fn wait_daemon_ready(
        daemons: &DaemonManager,
        id: &str,
        port: u16,
        timeout: Duration,
        mut checkpoint: impl FnMut() -> Result<(), ToolsError>,
    ) -> Result<bool, ToolsError> {
        let started = Instant::now();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        loop {
            checkpoint()?;
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero()
                || !daemons.status(id).is_ok_and(|s| s.state == harness_types::events::DaemonState::Running)
            {
                return Ok(false);
            }
            if std::net::TcpStream::connect_timeout(&addr, left.min(Duration::from_millis(100))).is_ok() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(25).min(left));
        }
    }
}
