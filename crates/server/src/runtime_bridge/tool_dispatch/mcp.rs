//! Tools of MCP servers.

use super::*;
use permissions::{ApprovalPolicy, Gate, MovedApproval};

/// This tool drives the real mouse and keyboard. The user confirms every call, whatever policies and rules say.
pub(super) const HOST_INPUT: &str = "host_real_input";

impl ToolCall {
    pub(super) async fn run_mcp(&self, moved: Option<MovedApproval>) -> CallResult {
        let (runner, name) = (&self.runner, self.name.as_str());
        let Some(host) = runner.mcp_host.as_deref() else {
            return Err(self.fail(format!("CAPABILITY_UNSUPPORTED: MCP host not attached for '{name}'")));
        };
        let Some((server, tool)) = harness_tools::mcp::parse_mcp_tool_name(name) else {
            return Err(self.fail(format!("INVALID_ARGUMENT: malformed MCP tool name '{name}'")));
        };
        if let Some((_, approval)) = moved {
            self.await_answer(approval).await?;
        } else if self.effect_class != "read" {
            let ruled = || tool != HOST_INPUT && runner.permissions.has_always_rule(runner.permission_session(), name);
            match ApprovalPolicy::from(self.policy.as_str()).gate(false, ruled) {
                Gate::Allow if tool != HOST_INPUT => (),
                Gate::Deny => return Err(self.fail(permissions::denied(name))),
                Gate::Allow | Gate::Ask => self.ask(json!([server, tool]), self.input.clone()).await?,
            }
        }
        let hint = self.soft_gate(true)?;
        let token = CancelToken::new();
        let called = tokio::select! {
            _ = self.cancel.cancelled() => {
                token.cancel();
                Err("CANCELLED: MCP tool call cancelled".to_owned())
            }
            result = host.call_tool(server, tool, self.input.clone(), Some(&runner.store), token.clone()) => result,
        };
        let out = called.map_err(|error| self.fail(error))?;
        let (shown, cut) = card_output(&out.output);
        let state = if out.is_error { "failed" } else { "completed" };
        self.card(state, json!({"output": shown, "output_truncated": cut}));
        let output = runner.behavior_gate_postprocess_classic(&self.features, 0, hint.as_ref(), None, out.output);
        Ok(ToolExecResult { images: out.images, is_error: out.is_error, ..ToolExecResult::ok_readonly(output) })
    }
}
