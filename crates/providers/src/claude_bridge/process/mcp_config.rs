//! The MCP configuration file of a session.

use std::path::PathBuf;

use harness_types::ProviderError;
use serde_json::{json, Value};

use super::super::{resolve_node_bin, sanitize_path_token};
use crate::{ClaudeBridgeConfig, ClaudeMcpSessionEnv};

pub(crate) struct McpBundle {
    pub(crate) mcp_servers: Value,
    pub(crate) mcp_config_path: PathBuf,
}

pub(crate) fn build_mcp_bundle(
    session_id: &str,
    config: &ClaudeBridgeConfig,
    mcp_env: Option<&ClaudeMcpSessionEnv>,
    mcp_config_slot: &mut Option<PathBuf>,
) -> Result<Option<McpBundle>, ProviderError> {
    let Some(mcp) = mcp_env else {
        return Ok(None);
    };
    let Some(script) = config.mcp_server_script.as_deref() else {
        return Ok(None);
    };
    let node_bin = resolve_node_bin(config.node_bin.as_deref());
    let cleaned_script = harness_process::path_for_node(script);
    let node_bin = harness_process::path_for_node(&node_bin);
    let mut mcp_servers = json!({
        "harness": {
            "command": node_bin.to_string_lossy(),
            "args": [cleaned_script.to_string_lossy()],
            "alwaysLoad": true,
            "env": {
                "HARNESS_MCP_ENDPOINT": mcp.endpoint,
                "HARNESS_MCP_TOKEN": mcp.token,
                "HARNESS_MCP_BUILTINS_ONLY": "true",
                "HARNESS_READONLY": mcp.readonly.to_string(),
                "HARNESS_DISABLE_SUBAGENT": mcp.disable_subagent.to_string(),
                "HARNESS_SESSION_LOGS": mcp.allow_session_logs.to_string(),
                "HARNESS_BROWSER_ENABLED": (!mcp.disable_browser).to_string(),
            }
        }
    });
    if let Some(id) = &mcp.catalog_id {
        mcp_servers["harness"]["env"]["HARNESS_MCP_CATALOG"] = json!(id);
    }
    // Claude adds mcp__<server>__ itself. Give it an unqualified tools/list for each
    // logical server, using the same pinned catalog and permission-gated loopback.
    if let Some(id) = mcp.catalog_id.as_ref().filter(|_| !mcp.readonly) {
        let base = mcp_servers["harness"].clone();
        for name in &mcp.catalog_tools {
            let Some((server, _)) = harness_tools::mcp::parse_mcp_tool_name(name) else { continue };
            if server == "harness" || mcp_servers.get(server).is_some() {
                continue;
            }
            let mut scoped = base.clone();
            scoped["env"]["HARNESS_MCP_CATALOG"] = json!(id);
            scoped["env"]["HARNESS_MCP_SERVER"] = json!(server);
            mcp_servers[server] = scoped;
        }
    }
    let cfg_path = std::env::temp_dir().join(format!(
        "harness-claude-mcp-{}-{}.json",
        std::process::id(),
        sanitize_path_token(session_id)
    ));
    let payload = serde_json::to_string_pretty(&json!({ "mcpServers": mcp_servers }))
        .map_err(|e| ProviderError::Protocol { message: format!("serialize claude mcp config failed: {e}") })?;
    crate::private_file::write(&cfg_path, payload.as_bytes()).map_err(|e| ProviderError::Transport {
        message: format!("write claude mcp config {} failed: {e}", cfg_path.display()),
        retryable: false,
    })?;
    *mcp_config_slot = Some(cfg_path.clone());
    Ok(Some(McpBundle { mcp_servers, mcp_config_path: cfg_path }))
}
