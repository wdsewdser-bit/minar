//! A call of a tool, with one new connection if the old one was lost.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use harness_store::Store;
use serde_json::{json, Value};

use super::connection::{CallFailure, LiveStdioConnection, CALL_CANCELLED};
use super::host::{McpHost, ServerSlot};
use super::result::{decode_mcp_call_result, McpCallOutput};
use crate::jobs::CancelToken;

/// What a call finds at the place of its server.
enum Found {
    Live(Arc<LiveStdioConnection>),
    Connecting,
    /// The connection is gone; or it was never made, for this reason.
    Lost(Option<String>),
}

impl McpHost {
    /// Calls a tool. A connection that was lost before the call is made again once. One that breaks during the call is not:
    /// the tool may have run.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        store: Option<&Store>,
        cancel: CancelToken,
    ) -> Result<McpCallOutput, String> {
        if cancel.is_cancelled() {
            return Err(CALL_CANCELLED.to_owned());
        }
        let params = json!({ "name": tool, "arguments": arguments });
        let mut conn = self.connection_for_tool(server, tool, &cancel).await?;
        let mut sent = conn.request("tools/call", &params, &cancel).await;
        if sent.is_err() && !conn.is_alive() && !cancel.is_cancelled() {
            // It died before the request could go out.
            conn = self.connection_for_tool(server, tool, &cancel).await?;
            sent = conn.request("tools/call", &params, &cancel).await;
        }
        let (id, reply) = sent?;
        let give_up = |reason: &str| {
            conn.forget(id);
            let _ = conn.notify("notifications/cancelled", Some(&json!({ "requestId": id, "reason": reason })));
        };
        let timeout = conn.config.timeout();
        let lost = tokio::select! {
            _ = cancel.cancelled() => {
                give_up("cancelled");
                return Err(CALL_CANCELLED.to_owned());
            }
            _ = tokio::time::sleep(timeout) => {
                give_up("timeout");
                let seconds = timeout.as_secs();
                return Err(format!(
                    "MCP tool '{server}/{tool}' timed out after {seconds}s; outcome unknown, not retried"
                ));
            }
            reply = reply => match reply {
                Ok(Ok(result)) => return Ok(decode_mcp_call_result(server, tool, result, store)),
                Ok(Err(CallFailure::Rpc(text))) => return Err(text),
                Ok(Err(CallFailure::Disconnected(reason))) => reason,
                Err(_) => "channel closed".to_owned(),
            },
        };
        self.rebuild_snapshot();
        Err(format!("MCP server '{server}' disconnected during tool call: {}", conn.explain(&lost)))
    }

    /// A tool that is not listed can still be called by name, so the list is checked again here, with the configuration
    /// of this connection: after a reconnect the new list counts.
    async fn connection_for_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancelToken,
    ) -> Result<Arc<LiveStdioConnection>, String> {
        let conn = self.live_connection(server, cancel).await?;
        if !conn.config.allows_tool(tool) {
            return Err(format!(
                "PERMISSION_DENIED: MCP tool '{tool}' is not enabled in the settings of server '{server}'"
            ));
        }
        Ok(conn)
    }

    fn find(&self, server: &str) -> Result<Found, String> {
        match self.inner.slots.lock().expect("mcp_slots").get(server) {
            Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Found::Live(Arc::clone(conn))),
            Some(ServerSlot::Connected(_)) => Ok(Found::Lost(None)),
            Some(ServerSlot::Error(reason)) => Ok(Found::Lost(Some(reason.clone()))),
            Some(ServerSlot::Connecting(_)) => Ok(Found::Connecting),
            Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
            None => Err(format!("MCP server '{server}' is not configured")),
        }
    }

    /// The connection of a server; waits for one that is being made, and makes a lost one again.
    async fn live_connection(&self, server: &str, cancel: &CancelToken) -> Result<Arc<LiveStdioConnection>, String> {
        if let Found::Live(conn) = self.find(server)? {
            return Ok(conn);
        }
        // Calls to one server take turns here, so only the first makes a new connection.
        let lock = self.server_reconnect_lock(server);
        let _turn = tokio::select! {
            guard = lock.lock() => guard,
            _ = cancel.cancelled() => return Err(CALL_CANCELLED.to_owned()),
        };
        let patience = self.config().servers.get(server).map(|cfg| cfg.timeout()).unwrap_or_default();
        let deadline = tokio::time::Instant::now() + patience + Duration::from_secs(5);
        loop {
            let changed = self.inner.slot_notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.find(server)? {
                Found::Live(conn) => return Ok(conn),
                Found::Lost(_) => break,
                Found::Connecting if self.inner.shutting_down.load(Ordering::Acquire) => {
                    return Err("MCP host is shutting down".to_owned());
                }
                Found::Connecting => {}
            }
            tokio::select! {
                _ = changed => {}
                _ = cancel.cancelled() => return Err(CALL_CANCELLED.to_owned()),
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(format!("MCP server '{server}' connect timed out"));
                }
            }
        }

        let (host, name) = (self.clone(), server.to_owned());
        let reconnect = tokio::task::spawn_blocking(move || host.reconnect_if_dead_sync(&name));
        tokio::select! {
            done = reconnect => done.map_err(|e| format!("MCP reconnect task failed: {e}"))??,
            _ = cancel.cancelled() => return Err(CALL_CANCELLED.to_owned()),
        }
        match self.find(server)? {
            Found::Live(conn) => Ok(conn),
            Found::Lost(Some(reason)) => Err(format!("MCP server '{server}' unavailable: {reason}")),
            Found::Lost(None) | Found::Connecting => Err(format!("MCP server '{server}' disconnected")),
        }
    }
}
