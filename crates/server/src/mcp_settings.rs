//! The settings of the MCP servers: where they are stored, and the calls of the settings page.

use harness_store::{meta, Store};
use harness_tools::mcp::{validate_mcp_config, McpConfig};
use serde_json::{json, Value};

use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};

const SETTINGS: &str = "mcp_settings";
/// Settings that could not be read, kept when new ones take their place.
const UNREADABLE_SETTINGS: &str = "mcp_settings_unreadable";

/// The stored settings, empty ones when nothing is stored, or why they cannot be used.
fn stored_config(store: &Store) -> std::result::Result<McpConfig, String> {
    let raw = store.read_with(|c| meta::get_raw(c, SETTINGS)).map_err(|error| error.to_string())?;
    let Some(raw) = raw else { return Ok(McpConfig::default()) };
    let config = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    validate_mcp_config(&config)?;
    Ok(config)
}

impl ProviderRegistry {
    /// Starts the stored MCP servers. Settings that this version cannot read start none: they stay stored, and the
    /// settings page says what is wrong with them.
    pub(crate) fn start_stored_mcp_servers(&self, store: &Store) {
        let mut settings_error = self.mcp_settings_error.lock().expect("MCP settings");
        let config = stored_config(store);
        *settings_error = config.as_ref().err().cloned();
        if let Some(error) = &*settings_error {
            eprintln!("the MCP settings cannot be used, no MCP server is started: {error}");
        }
        self.mcp_host.apply_config_background(config.unwrap_or_default());
    }

    pub fn mcp_get(&self) -> Value {
        let mut state = self.mcp_host.settings_json();
        if let Some(error) = &*self.mcp_settings_error.lock().expect("MCP settings") {
            state["config_error"] = json!(error);
        }
        state
    }

    pub async fn mcp_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let raw_cfg = params.get("config").cloned().unwrap_or(params);
        let cfg: McpConfig = serde_json::from_value(raw_cfg).map_err(|_| Error::invalid())?;
        if validate_mcp_config(&cfg).is_err() {
            return Err(Error::invalid());
        }
        let serialized = serde_json::to_string(&cfg).map_err(|_| Error::internal())?;
        {
            let mut settings_error = self.mcp_settings_error.lock().expect("MCP settings");
            let unreadable = settings_error.is_some();
            let store = self.store().ok_or_else(Error::internal)?;
            store.write_with(move |tx, _| {
                if unreadable {
                    if let Some(old) = meta::get_raw(tx, SETTINGS)? {
                        meta::set_raw(tx, UNREADABLE_SETTINGS, &old)?;
                    }
                }
                meta::set_raw(tx, SETTINGS, &serialized)
            })?;
            *settings_error = None;
            self.mcp_host.apply_config_background(cfg);
        }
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
        self.mcp_host.reconnect_server_background(server.as_deref()).map_err(|_| Error::invalid())?;
        Ok(self.mcp_get())
    }
}
