//! What a hot switch moves to the next process for each run_code program that is still running.

use super::*;
use harness_tools::{exec::keeper::KeeperBash, jobs::KeeperRunCodeJob};
use serde::{Deserialize, Serialize};
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Config {
    pub(super) job: KeeperRunCodeJob,
    pub(super) features: HarnessFeatures,
    pub(super) policy: String,
    pub(super) output_cap: usize,
    pub(super) squash: bool,
    pub(super) hint: Option<harness_runtime::SoftGateHint>,
    pub(super) timeout_ms: u64,
    /// Set if the whole call may take longer than the script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lifetime_ms: Option<u64>,
    #[serde(skip)]
    pub(super) lease_ready: Option<Arc<tokio::sync::Notify>>,
}

impl Config {
    pub(super) fn lifetime_deadline(&self) -> i64 {
        use crate::bridge_mcp::jobs::{run_code_lifetime, run_code_start_limit};
        let lifetime = self
            .lifetime_ms
            .unwrap_or((run_code_start_limit() + run_code_lifetime(self.timeout_ms)).as_millis() as u64);
        self.job.record.created_at_ms.saturating_add(lifetime as i64)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Request {
    pub(super) req_id: String,
    #[serde(rename = "tool")]
    pub(super) name: String,
    #[serde(default)]
    pub(super) args: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct HostSnapshot {
    #[serde(default)]
    pub(super) steered: bool,
    pub(super) images: Vec<harness_types::ToolImage>,
    pub(super) tracked: bool,
    pub(super) slump: Vec<Option<harness_runtime::SlumpSignal>>,
    pub(super) summary: run_code_host::HSummaryTracker,
}

impl HostSnapshot {
    pub(super) fn capture(host: &SessionRunCodeHost) -> Self {
        Self {
            steered: host.job_execution.as_ref().is_some_and(JobExecution::was_steered),
            images: host.images.clone(),
            tracked: host.tracked_op_succeeded,
            slump: host.slump_outcomes.clone(),
            summary: host.h_summary.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Driver {
    // Read manifests produced by the Bash-only driver.
    Legacy { batch: u64, req: Request, shell: KeeperBash },
    Saved { batch: Box<harness_tools::gateway::KeeperBatch>, boundary: Boundary },
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Boundary {
    Poll,
    Reply(Value),
    Call(Request, Box<HostWait>),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum HostWait {
    BeforeCall,
    Bash(KeeperBash),
    Approval(Approval),
    DaemonReady { reply: Value, deadline_ms: i64 },
    Verify { check: harness_tools::gateway::KeeperVerification, shell: KeeperBash },
    Children { selected: Vec<Value>, deadline_ms: i64 },
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime_bridge) struct RunCodeHandoff {
    pub(super) cfg: Config,
    pub(super) guest: Guest,
    pub(super) host: HostSnapshot,
    #[serde(flatten)]
    pub(super) driver: Driver,
}

impl RunCodeHandoff {
    pub(in crate::runtime_bridge) fn is_held(&self) -> bool {
        self.cfg.job.held
    }

    pub(in crate::runtime_bridge) fn holds_write_lease(&self) -> bool {
        matches!(&self.driver, Driver::Saved { boundary: Boundary::Call(_, wait), .. }
            if matches!(wait.as_ref(), HostWait::Verify { .. }))
    }

    pub(in crate::runtime_bridge) fn prepare(&self, processes: &dyn KeeperProcesses) -> std::io::Result<()> {
        if processes.status(&self.guest.id)?.pid != self.guest.pid {
            return Err(std::io::Error::other("keeper run_code PID differs from handoff"));
        }
        match &self.driver {
            Driver::Legacy { shell, .. } => shell.prepare(processes)?,
            Driver::Saved { boundary: Boundary::Call(_, wait), .. } => {
                if let HostWait::Bash(shell) | HostWait::Verify { shell, .. } = wait.as_ref() {
                    shell.prepare(processes)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}
