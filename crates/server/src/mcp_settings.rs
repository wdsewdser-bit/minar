//! MCP 服务器配置持久化、运行时连接状态与重连管理。

use harness_tools::mcp::{validate_mcp_config, McpConfig};
use serde_json::{json, Value};

use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};

const MCP_SETTINGS_META_KEY: &str = "mcp_settings";

pub(crate) fn load_mcp_config_from_store(store: &harness_store::Store) -> McpConfig {
    store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT value_json FROM meta WHERE key=?1",
                [MCP_SETTINGS_META_KEY],
                |r| r.get::<_, String>(0),
            )
            .ok())
        })
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<McpConfig>(&raw).ok())
        .filter(|cfg| validate_mcp_config(cfg).is_ok())
        .unwrap_or_else(McpConfig::default_with_anode_example)
}

impl ProviderRegistry {
    pub fn mcp_get(&self) -> Value {
        json!({
            "config": self.mcp_host.config(),
            "runtime": self.mcp_host.status_json(),
        })
    }

    pub async fn mcp_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let raw_cfg = params.get("config").cloned().unwrap_or(params);
        let cfg: McpConfig = serde_json::from_value(raw_cfg).map_err(|_| Error::invalid())?;
        if validate_mcp_config(&cfg).is_err() {
            return Err(Error::invalid());
        }
        let serialized = serde_json::to_string(&cfg).map_err(|_| Error::internal())?;
        let store = self.store().ok_or_else(Error::internal)?;
        store.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                [MCP_SETTINGS_META_KEY, serialized.as_str()],
            )?;
            Ok(())
        })?;
        let host = std::sync::Arc::clone(&self.mcp_host);
        tokio::task::spawn_blocking(move || host.apply_config_sync(cfg))
            .await
            .map_err(|_| Error::internal())?;
        Ok(self.mcp_get())
    }

    pub async fn mcp_reconnect(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let server = match params.get("server") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => return Err(Error::invalid()),
        };
        let host = std::sync::Arc::clone(&self.mcp_host);
        tokio::task::spawn_blocking(move || host.reconnect_server_sync(server.as_deref()))
            .await
            .map_err(|_| Error::internal())?
            .map_err(|_| Error::invalid())?;
        Ok(self.mcp_get())
    }
}
