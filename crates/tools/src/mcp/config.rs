//! The configuration of the MCP servers.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(super) const DEFAULT_MCP_TIMEOUT_SECS: u64 = 120;

const MAX_MCP_TIMEOUT_SECS: u64 = 3600;

fn default_mcp_timeout_secs() -> u64 {
    DEFAULT_MCP_TIMEOUT_SECS
}

/// The configuration of one MCP server that talks over stdin and stdout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub enabled: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Seconds that a request may take, 120 by default.
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
    /// The tools to offer; empty means all that the server has, except blocked_tools.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Tools that are never offered (for example seat_stop, host_real_input).
    #[serde(default)]
    pub blocked_tools: Vec<String>,
}

impl McpServerConfig {
    pub(super) fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(1, MAX_MCP_TIMEOUT_SECS))
    }

    /// A blocked name always wins; an empty list of allowed names allows every other. Listing and calling both ask here.
    pub(super) fn allows_tool(&self, tool: &str) -> bool {
        let named = |list: &[String]| list.iter().any(|name| name == tool);
        !named(&self.blocked_tools) && (self.allowed_tools.is_empty() || named(&self.allowed_tools))
    }
}

/// The configuration of all MCP servers, sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfig {
    /// An example entry for the Anode MCP server, not enabled.
    pub fn default_with_anode_example() -> Self {
        let mut servers = BTreeMap::new();
        servers.insert(
            "anode".to_owned(),
            McpServerConfig {
                enabled: false,
                command: String::new(),
                args: vec!["mcp".to_owned()],
                env: BTreeMap::new(),
                cwd: None,
                timeout_secs: DEFAULT_MCP_TIMEOUT_SECS,
                allowed_tools: vec![
                    "anode_guide".into(),
                    "seat_status".into(),
                    "seat_lease".into(),
                    "seat_capabilities".into(),
                    "seat_run".into(),
                    "seat_windows".into(),
                    "seat_observe".into(),
                    "seat_element".into(),
                    "seat_wait".into(),
                    "seat_screenshot".into(),
                    "seat_click".into(),
                    "seat_type".into(),
                    "seat_key".into(),
                    "seat_exec".into(),
                    "seat_job".into(),
                ],
                blocked_tools: vec!["seat_stop".into(), "host_real_input".into()],
            },
        );
        Self { servers }
    }
}

pub(crate) fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("MCP server name must not be empty".to_owned());
    }
    if name.contains("__") {
        return Err(format!("MCP server name '{name}' must not contain '__'"));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("MCP server name '{name}' may only contain ASCII letters, digits, '_' or '-'"));
    }
    Ok(())
}

pub fn validate_mcp_config(cfg: &McpConfig) -> Result<(), String> {
    for (name, srv) in &cfg.servers {
        validate_mcp_server_name(name)?;
        if srv.enabled && srv.command.trim().is_empty() {
            return Err(format!("enabled MCP server '{name}' must specify a command"));
        }
        if srv.timeout_secs == 0 || srv.timeout_secs > MAX_MCP_TIMEOUT_SECS {
            return Err(format!("MCP server '{name}' timeout_secs must be between 1 and {MAX_MCP_TIMEOUT_SECS}"));
        }
    }
    Ok(())
}
