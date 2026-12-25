//! A call of a tool, with one new connection if the old one was lost.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_store::Store;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::config::DEFAULT_MCP_TIMEOUT_SECS;
use super::connection::{CallFailure, LiveStdioConnection};
use super::host::{McpHost, ServerSlot};
use super::result::{decode_mcp_call_result, McpCallOutput};
use crate::jobs::CancelToken;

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
            return Err("CANCELLED: MCP tool call cancelled".to_owned());
        }
        let mut conn = self.connection_for_tool(server, tool, &cancel).await?;
        let mut timeout = Duration::from_secs(conn.config.timeout_secs.max(1));
        let (id, rx) = match conn
            .send_request_rx_async(
                "tools/call",
                json!({
                    "name": tool,
                    "arguments": arguments.clone(),
                }),
                timeout,
                &cancel,
            )
            .await
        {
            Ok(pair) => pair,
            Err(_) if !conn.is_alive() && !cancel.is_cancelled() => {
                // Connection died before the request could be dispatched; serialize one reconnect attempt.
                conn = self.connection_for_tool(server, tool, &cancel).await?;
                timeout = Duration::from_secs(conn.config.timeout_secs.max(1));
                conn.send_request_rx_async(
                    "tools/call",
                    json!({
                        "name": tool,
                        "arguments": arguments,
                    }),
                    timeout,
                    &cancel,
                )
                .await?
            }
            Err(err) => return Err(err),
        };

        let notify = Arc::new(Notify::new());
        let notify_hook = Arc::clone(&notify);
        let _guard = cancel.on_cancel(move || notify_hook.notify_one());

        let result_val = tokio::select! {
            _ = async {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if cancel.is_cancelled() { return; }
                notified.await;
            } => {
                conn.pending.lock().expect("pending").remove(&id);
                let _ = conn.try_send_notification("notifications/cancelled", Some(json!({ "requestId": id, "reason": "cancelled" })));
                return Err("CANCELLED: MCP tool call cancelled".to_owned());
            }
            _ = tokio::time::sleep(timeout) => {
                conn.pending.lock().expect("pending").remove(&id);
                let _ = conn.try_send_notification("notifications/cancelled", Some(json!({ "requestId": id, "reason": "timeout" })));
                return Err(format!("MCP tool '{server}/{tool}' timed out after {}s; outcome unknown, not retried", timeout.as_secs()));
            }
            res = rx => {
                match res {
                    Ok(Ok(v)) => v,
                    Ok(Err(CallFailure::Rpc(err))) => return Err(err.format()),
                    lost => {
                        let _ = self.rebuild_snapshot();
                        let reason = match lost {
                            Ok(Err(CallFailure::Disconnected(reason))) => reason,
                            _ => "channel closed".to_owned(),
                        };
                        return Err(format!("MCP server '{server}' disconnected during tool call: {}", conn.explain(&reason)));
                    }
                }
            }
        };

        Ok(decode_mcp_call_result(server, tool, result_val, store))
    }

    /// A tool that is not listed can still be called by name, so the list is checked again here, with the configuration
    /// of this connection: after a reconnect the new list counts.
    async fn connection_for_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancelToken,
    ) -> Result<Arc<LiveStdioConnection>, String> {
        let conn = self.get_connected_or_reconnect(server, cancel).await?;
        if !conn.config.allows_tool(tool) {
            return Err(format!(
                "PERMISSION_DENIED: MCP tool '{tool}' is not enabled in the settings of server '{server}'"
            ));
        }
        Ok(conn)
    }

    async fn get_connected_or_reconnect(
        &self,
        server: &str,
        cancel: &CancelToken,
    ) -> Result<Arc<LiveStdioConnection>, String> {
        let fast = {
            let slots = self.inner.slots.lock().expect("mcp_slots");
            match slots.get(server) {
                Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Some(Arc::clone(conn))),
                Some(ServerSlot::Connected(_)) | Some(ServerSlot::Error(_)) | Some(ServerSlot::Connecting(_)) => {
                    Ok(None)
                }
                Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
                None => Err(format!("MCP server '{server}' is not configured")),
            }
        }?;
        if let Some(conn) = fast {
            return Ok(conn);
        }

        let cancel_notify = Arc::new(Notify::new());
        let cancel_hook = Arc::clone(&cancel_notify);
        let _cancel_guard = cancel.on_cancel(move || cancel_hook.notify_waiters());
        let wait_cancel = || {
            let notify = Arc::clone(&cancel_notify);
            let token = cancel.clone();
            async move {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if token.is_cancelled() {
                    return;
                }
                notified.await;
            }
        };

        // Serialize concurrent reconnects per server without blocking Tokio worker threads.
        let lock = self.server_reconnect_lock(server);
        let _reconnect_guard = tokio::select! {
            guard = lock.lock() => guard,
            _ = wait_cancel() => return Err("CANCELLED: MCP tool call cancelled".to_owned()),
        };

        let wait_timeout = {
            let cfg = self.inner.config.lock().expect("mcp_config");
            let secs = cfg.servers.get(server).map(|s| s.timeout_secs.max(1)).unwrap_or(DEFAULT_MCP_TIMEOUT_SECS);
            Duration::from_secs(secs.saturating_add(5))
        };
        let wait_deadline = Instant::now() + wait_timeout;

        loop {
            let notified = self.inner.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let state = {
                let slots = self.inner.slots.lock().expect("mcp_slots");
                match slots.get(server) {
                    Some(ServerSlot::Connected(conn)) if conn.is_alive() => {
                        return Ok(Arc::clone(conn));
                    }
                    Some(ServerSlot::Disabled) => {
                        return Err(format!("MCP server '{server}' is disabled"));
                    }
                    None => {
                        return Err(format!("MCP server '{server}' is not configured"));
                    }
                    Some(ServerSlot::Connecting(_)) => true,
                    Some(ServerSlot::Connected(_)) | Some(ServerSlot::Error(_)) => false,
                }
            };
            if !state {
                break;
            }
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return Err("MCP host is shutting down".to_owned());
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("MCP server '{server}' connect timed out"));
            }
            tokio::select! {
                _ = notified => {}
                _ = wait_cancel() => return Err("CANCELLED: MCP tool call cancelled".to_owned()),
                _ = tokio::time::sleep(remaining) => {
                    return Err(format!("MCP server '{server}' connect timed out"));
                }
            }
        }

        let host = self.clone();
        let srv = server.to_owned();
        let reconnect_task = tokio::task::spawn_blocking(move || host.reconnect_if_dead_sync(&srv));
        tokio::select! {
            res = reconnect_task => {
                res.map_err(|e| format!("MCP reconnect task failed: {e}"))??;
            }
            _ = wait_cancel() => {
                return Err("CANCELLED: MCP tool call cancelled".to_owned());
            }
        }

        let slots = self.inner.slots.lock().expect("mcp_slots");
        match slots.get(server) {
            Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Arc::clone(conn)),
            Some(ServerSlot::Error(err)) => Err(format!("MCP server '{server}' unavailable: {err}")),
            Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
            _ => Err(format!("MCP server '{server}' disconnected")),
        }
    }
}
