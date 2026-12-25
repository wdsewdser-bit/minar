//! Generic MCP client host over stdio JSON-RPC 2.0 using windowless \`harness-process\` spawning.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use host::ServerSlot;

mod call;
mod config;
mod connection;
mod host;
mod result;
mod stdio;
#[cfg(test)]
mod tests;

pub use config::{validate_mcp_config, validate_mcp_server_name, McpConfig, McpServerConfig};
pub use host::{McpCatalogSnapshot, McpHost};
pub use result::McpCallOutput;

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

pub fn qualify_mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

pub fn parse_mcp_tool_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

pub fn is_mcp_tool_name(name: &str) -> bool {
    !name.starts_with("mcp__harness__") && parse_mcp_tool_name(name).is_some()
}

/// Old Anode events used a single separator. Do not guess a server for other legacy names.
pub fn restore_legacy_anode_tool_name(name: &str) -> String {
    if parse_mcp_tool_name(name).is_none() {
        if let Some(tool) = name.strip_prefix("mcp__anode_").filter(|tool| !tool.is_empty()) {
            return qualify_mcp_tool_name("anode", tool);
        }
    }
    name.to_owned()
}

/// Sorts tools by (server, tool), so that the prompt prefix has the same bytes every time.
pub fn sort_mcp_tool_values(tools: &mut [Value]) {
    tools.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        let ak = parse_mcp_tool_name(an).unwrap_or(("", an));
        let bk = parse_mcp_tool_name(bn).unwrap_or(("", bn));
        ak.cmp(&bk).then_with(|| an.cmp(bn))
    });
}

fn normalize_input_schema(schema: &Value) -> Value {
    let mut map = match schema.as_object() {
        Some(obj) => obj.clone(),
        None => serde_json::Map::new(),
    };
    if !map.contains_key("type") {
        map.insert("type".to_owned(), json!("object"));
    }
    if map.get("type").and_then(Value::as_str) == Some("object") && !map.contains_key("properties") {
        map.insert("properties".to_owned(), json!({}));
    }
    Value::Object(map)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub server: String,
    pub name: String,
    pub qualified_name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
}

impl McpToolInfo {
    pub fn to_tool_schema_value(&self) -> Value {
        json!({
            "name": self.qualified_name,
            "description": self.description,
            "parameters": normalize_input_schema(&self.input_schema),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    Disabled,
    Connecting,
    Connected,
    Disconnected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerRuntimeStatus {
    pub name: String,
    pub enabled: bool,
    pub state: McpConnectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tool_count: usize,
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

impl McpServerRuntimeStatus {
    fn from_slot(name: &str, enabled: bool, slot: Option<&ServerSlot>) -> Self {
        let status = Self {
            name: name.to_owned(),
            enabled,
            state: if enabled { McpConnectionState::Connecting } else { McpConnectionState::Disabled },
            error: None,
            tool_count: 0,
            tools: Vec::new(),
            instructions: None,
            pid: None,
        };
        match slot {
            Some(ServerSlot::Connected(conn)) => {
                let error = (!conn.is_alive()).then(|| {
                    let reason = conn.disconnect_reason.lock().expect("disconnect_reason").clone();
                    reason.unwrap_or_else(|| "process exited".to_owned())
                });
                Self {
                    state: match error {
                        None => McpConnectionState::Connected,
                        Some(_) => McpConnectionState::Disconnected,
                    },
                    error,
                    tool_count: conn.tools.len(),
                    tools: conn.tools.iter().map(|t| t.qualified_name.clone()).collect(),
                    instructions: conn.instructions.clone(),
                    pid: Some(conn.pid),
                    ..status
                }
            }
            Some(ServerSlot::Error(err)) => {
                Self { state: McpConnectionState::Error, error: Some(err.clone()), ..status }
            }
            Some(ServerSlot::Connecting(_) | ServerSlot::Disabled) | None => status,
        }
    }
}
