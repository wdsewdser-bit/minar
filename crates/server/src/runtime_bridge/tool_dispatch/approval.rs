//! The approval of a tool call.

use super::*;
use permissions::{ApprovalPolicy, Gate, MovedApproval, OpenApproval};

impl ToolCall {
    /// Returns once the call may run.
    pub(super) async fn approve(self: &Arc<Self>, moved: Option<MovedApproval>) -> CallResult<()> {
        if let Some((_, approval)) = moved {
            return self.await_answer(approval).await;
        }
        let policy = ApprovalPolicy::from(self.policy.as_str());
        let file_write = is_file_write_tool(&self.name);
        if !is_mutating_tool(&self.name) || policy.allows(file_write) {
            return Ok(());
        }
        // Matching a rule for a directory resolves links on the disk, and the preview compares a file with its new text.
        let call = self.clone();
        let (gate, resources, preview) = off_worker(move || {
            let (runner, root) = (&call.runner, &call.runner.workspace_root);
            let resources = permissions::approval_resources(&call.name, &call.input, Some(root));
            let gate = policy.gate(file_write, || {
                runner.permissions.always_allows(runner.permission_session(), &[&call.name], &resources)
            });
            let preview = (gate == Gate::Ask).then(|| tool_permission_preview(root, &call.name, &call.input));
            (gate, resources, preview)
        })
        .await;
        match gate {
            Gate::Allow => Ok(()),
            Gate::Deny => Err(self.fail(permissions::denied(&self.name))),
            Gate::Ask => self.ask(resources, preview.unwrap_or_default()).await,
        }
    }

    /// Shows the call to the user and waits for the answer.
    pub(super) async fn ask(&self, resources: Value, preview: Value) -> CallResult<()> {
        let (permissions, session) = (&self.runner.permissions, self.runner.permission_session());
        let (id, movable) = (self.id.as_str(), self.is_movable());
        match permissions.open_request(session, id, &self.name, resources, preview, movable).await {
            Ok(approval) => self.await_answer(approval).await,
            Err(_) => Err(self.fail("PERMISSION_DENIED: failed to open permission request")),
        }
    }

    /// Whether a call that has only asked so far can go on in the next process. A background job is a task of its own,
    /// which stays behind when the handler of the call lets go.
    pub fn is_movable(&self) -> bool {
        self.job.is_none()
    }

    pub(super) async fn await_answer(&self, (id, answer, deadline): OpenApproval) -> CallResult<()> {
        match self.runner.permissions.await_decision(&id, answer, deadline, &self.cancel, None).await {
            Ok(PermissionDecisionKind::Reject) => {
                Err(self.fail(format!("PERMISSION_DENIED: '{}' was not approved", self.name)))
            }
            Ok(_) => Ok(()),
            // The turn was stopped. A hot switch drops this future instead, so the card of a call that moves to the
            // next process stays open.
            Err(_) => {
                let what = if harness_tools::mcp::is_mcp_tool_name(&self.name) { "MCP tool call" } else { "tool call" };
                Err(self.stopped(&format!("CANCELLED: {what} cancelled while awaiting permission")))
            }
        }
    }
}
