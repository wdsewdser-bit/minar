//! The config file of the server, its defaults, and the providers it describes.

mod upgrade;

use crate::files::write_atomic;
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

use harness_providers::{
    catalog::assemble_with_images, AgyBridge, AgyBridgeConfig, ClaudeBridge, ClaudeBridgeConfig, ImageResolver,
};
use harness_server::{
    image_resolver::StoreImageResolver,
    replay::Dispatcher,
    runtime_bridge::{ProviderEntry, ProviderRegistry},
};
use harness_types::{
    ids::ProviderId,
    tiers::{ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
};
use serde::{Deserialize, Serialize};

pub use harness_providers::catalog::ProviderConfig;

/// Tier binding target config.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierBindingTargetConfig {
    pub provider_id: String,
    pub model_id: String,
    pub default_thinking: ThinkingLevel,
}

/// Primary and optional fallback binding config for a tier.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierBindingConfig {
    pub primary: TierBindingTargetConfig,
    #[serde(default)]
    pub fallback: Option<TierBindingTargetConfig>,
}

/// Four-tier binding configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierConfigMap {
    pub low: TierBindingConfig,
    pub med: TierBindingConfig,
    pub high: TierBindingConfig,
    pub xhigh: TierBindingConfig,
}

/// LAN ingress configuration, off by default.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LanConfig {
    /// Also listen on LAN addresses besides loopback.
    #[serde(default)]
    pub enabled: bool,
    /// Explicit LAN IPv4 addresses; auto-detected when empty.
    #[serde(default)]
    pub addresses: Vec<String>,
}

/// Resolve LAN listeners: CLI beats config, explicit beats detection, RFC1918 only.
pub fn resolve_lan_addresses(
    config: &LanConfig,
    cli_enabled: bool,
    cli_addresses: &[String],
) -> Result<Vec<Ipv4Addr>, String> {
    let enabled = cli_enabled || config.enabled || !cli_addresses.is_empty();
    if !enabled {
        return Ok(Vec::new());
    }
    let explicit: &[String] = if cli_addresses.is_empty() { &config.addresses } else { cli_addresses };
    let mut addresses = Vec::new();
    if explicit.is_empty() {
        addresses.extend(harness_server::lan::local_ipv4_addresses());
        if addresses.is_empty() {
            return Err("no private IPv4 address found; pass --lan-address 192.168.x.x".to_owned());
        }
    } else {
        for raw in explicit {
            let ip: Ipv4Addr = raw.trim().parse().map_err(|_| format!("invalid LAN address: {raw}"))?;
            if ip.is_loopback() || !ip.is_private() {
                return Err(format!("LAN address must be a private non-loopback IPv4: {raw}"));
            }
            addresses.push(ip);
        }
    }
    // Keep order: detection priority or the --lan-address argument order; dedupe by first appearance.
    let mut seen = std::collections::BTreeSet::new();
    addresses.retain(|ip| seen.insert(*ip));
    if addresses.len() > 8 {
        return Err("too many LAN addresses".to_owned());
    }
    Ok(addresses)
}

/// Complete configuration for harness serve.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    /// AGY model context capacity overrides.
    #[serde(default)]
    pub agy_context_windows: std::collections::BTreeMap<String, u64>,
    /// The address of the local gateway of AGY for native Gemini requests. Without it: HARNESS_AGY_GATEWAY_URL, then
    /// AGY_GW_PORT, then http://127.0.0.1:8790.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_gateway_url: Option<String>,
    /// Local model capability overrides.
    #[serde(default)]
    pub model_overrides: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, harness_providers::ModelCapabilityOverride>,
    >,
    #[serde(default)]
    pub decision_api: harness_providers::decision::DecisionConfig,
    pub providers: Vec<ProviderConfig>,
    pub tiers: TierConfigMap,
    #[serde(default)]
    pub web_dist: Option<PathBuf>,
    #[serde(default)]
    pub lan: LanConfig,
    /// Policy for shell descendants on session close; independent of run completion.
    #[serde(default)]
    pub background_on_session_end: harness_tools::BackgroundOnSessionEnd,
}

impl Default for AppConfig {
    fn default() -> Self {
        let caps = harness_providers::CapabilityTable::default();
        // Public services only. The ones that need a key wait for it in the settings.
        let providers = [
            ("claude-bridge", "claude-bridge", "cli://claude", ""),
            ("agy", "agy", "cli://agy", ""),
            ("anthropic", "anthropic", "https://api.anthropic.com", "HARNESS_KEY_ANTHROPIC"),
            ("openai", "responses", "https://api.openai.com/v1", "HARNESS_KEY_OPENAI"),
            ("deepseek", "deepseek", "https://api.deepseek.com", "HARNESS_KEY_DEEPSEEK"),
        ]
        .map(|(id, kind, base_url, api_key_env)| ProviderConfig {
            id: id.into(),
            kind: kind.into(),
            base_url: base_url.into(),
            api_key_env: api_key_env.into(),
            models: caps.provider_wire_models(id),
            ..Default::default()
        });
        Self {
            agy_context_windows: std::collections::BTreeMap::new(),
            agy_gateway_url: None,
            model_overrides: std::collections::BTreeMap::new(),
            decision_api: Default::default(),
            providers: providers.into(),
            tiers: serde_json::from_str(r#"{"low":{"primary":{"provider_id":"claude-bridge","model_id":"claude-haiku-5-5","default_thinking":"off"},"fallback":null},"med":{"primary":{"provider_id":"claude-bridge","model_id":"claude-sonnet-5-5","default_thinking":"medium"},"fallback":{"provider_id":"agy","model_id":"gemini-4-hydrogen","default_thinking":"high"}},"high":{"primary":{"provider_id":"claude-bridge","model_id":"claude-opus-5-5","default_thinking":"high"},"fallback":null},"xhigh":{"primary":{"provider_id":"claude-bridge","model_id":"claude-opus-5-5","default_thinking":"xhigh"},"fallback":null}}"#).expect("builtin tiers"),
            web_dist: None,
            lan: LanConfig::default(),
            background_on_session_end: Default::default(),
        }
    }
}

/// The low tier shipped before.
fn retired_low_tier() -> serde_json::Value {
    serde_json::json!({"primary":{"provider_id":"workbuddy","model_id":"deepseek-v4.1-flash","default_thinking":"off"},"fallback":null})
}

impl AppConfig {
    /// Every tier default ever shipped, older ones first: the baseline for config tier sync.
    pub fn builtin_tier_bindings() -> Vec<TierBindingInfo> {
        let retired = serde_json::from_value(retired_low_tier()).expect("retired tier");
        let mut shipped = vec![to_binding(Tier::Low, &retired)];
        shipped.extend(Self::default().to_tier_bindings());
        shipped
    }

    /// Explicitly save listeners, preserving other and unknown fields.
    pub fn save_lan(path: &Path, addresses: &[Ipv4Addr]) -> Result<(), Box<dyn std::error::Error>> {
        let mut value = if path.is_file() {
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path)?)?
        } else {
            Self::default().to_file()?
        };
        if !value.is_object() {
            return Err("config must be an object".into());
        }
        value["lan"] = serde_json::json!({"enabled": !addresses.is_empty(), "addresses": addresses.iter().map(ToString::to_string).collect::<Vec<_>>()});
        Ok(write_atomic(path, serde_json::to_string_pretty(&value)?.as_bytes())?)
    }

    /// Writes the first config file, for the settings page and the user to edit.
    pub fn create(&self, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        Ok(write_atomic(path, serde_json::to_string_pretty(&self.to_file()?)?.as_bytes())?)
    }

    fn to_file(&self) -> serde_json::Result<serde_json::Value> {
        let mut value = serde_json::to_value(self)?;
        value["schema_version"] = serde_json::json!(Self::CURRENT_SCHEMA_VERSION);
        Ok(value)
    }

    /// Reads the config file and brings one of an older release up to date. Without a file
    /// in the default place the built-in values apply.
    pub fn load(explicit_path: Option<&Path>, auth_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let path = explicit_path.map(Path::to_path_buf).unwrap_or_else(|| auth_dir.join("config.json"));
        if !path.is_file() && explicit_path.is_none() {
            return Ok(Self::default());
        }
        Self::read(&path).map_err(|error| format!("{}: {error}", path.display()).into())
    }

    fn read(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(path)?;
        let mut value: serde_json::Value = serde_json::from_str(&text)?;
        if !value.is_object() {
            return Err("config must be an object".into());
        }
        if let Some(old_version) = upgrade::to_current(&mut value)? {
            // The file as it was stays beside the new one.
            let backup = path.with_file_name(format!("config.json.bak-schema-{old_version}"));
            if !backup.exists() {
                write_atomic(&backup, text.as_bytes())?;
            }
            write_atomic(path, serde_json::to_string_pretty(&value)?.as_bytes())?;
        }
        Self::parse_current_config(value)
    }

    pub const CURRENT_SCHEMA_VERSION: u64 = 20;

    // Used by the read-only release preflight; do not call the mutating loader.
    pub fn parse_current_config(value: serde_json::Value) -> Result<Self, Box<dyn std::error::Error>> {
        let config: Self = serde_json::from_value(value)?;
        if !config.decision_api.valid() {
            return Err("invalid decision API configuration".into());
        }
        Ok(config)
    }

    pub fn to_tier_bindings(&self) -> Vec<TierBindingInfo> {
        vec![
            to_binding(Tier::Low, &self.tiers.low),
            to_binding(Tier::Med, &self.tiers.med),
            to_binding(Tier::High, &self.tiers.high),
            to_binding(Tier::XHigh, &self.tiers.xhigh),
        ]
    }

    /// Build ProviderRegistry by reading API keys from env vars; missing keys do not panic.
    pub fn build_registry(&self, dispatcher: Dispatcher) -> Arc<ProviderRegistry> {
        self.build_registry_for_data(dispatcher, None)
    }

    /// Serve supplies its data directory; unknown ownership never permits cleanup.
    pub fn build_registry_for_data(&self, dispatcher: Dispatcher, data: Option<PathBuf>) -> Arc<ProviderRegistry> {
        let images = dispatcher.commit(|store| Ok(store.clone())).ok();
        let images = images.map(|store| Arc::new(StoreImageResolver(store)) as Arc<dyn ImageResolver>);
        let registry = ProviderRegistry::new(dispatcher);
        let registry = Arc::new(if data.is_some() { registry.with_agy_gateway_autostart() } else { registry });
        registry.configure_decision(self.decision_api.clone());
        registry.set_background_on_session_end(self.background_on_session_end);
        registry.set_config_model_overrides(self.model_overrides.clone());
        let agy_bridge = Arc::new(AgyBridge::new(AgyBridgeConfig {
            context_windows: self.agy_context_windows.clone(),
            agent_owner: data,
            ..AgyBridgeConfig::default()
        }));
        registry.set_agy_bridge(agy_bridge);
        if let Some(url) = self.agy_gateway_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            registry.set_agy_gateway_url(url);
        }
        let claude_bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig::default()));
        registry.set_claude_bridge(claude_bridge);
        for p in &self.providers {
            if harness_types::is_agy_kind(&p.kind) || harness_types::is_claude_kind(&p.kind) {
                registry.register(ProviderEntry {
                    id: p.id.clone(),
                    kind: p.kind.clone(),
                    base_url: p.base_url.clone(),
                    models: p.models.clone(),
                    has_key: true,
                    provider: None,
                });
                continue;
            }
            let key = if p.api_key_env.trim().is_empty() {
                None
            } else {
                harness_providers::user_env::key(&p.api_key_env).filter(|v| !v.trim().is_empty())
            };
            let has_key = key.is_some();
            let provider = key.and_then(|key| assemble_with_images(p, key, images.clone()));
            registry.register(ProviderEntry {
                id: p.id.clone(),
                kind: p.kind.clone(),
                base_url: p.base_url.clone(),
                models: p.models.clone(),
                has_key,
                provider,
            });
        }
        registry
    }
}

fn to_binding(tier: Tier, cfg: &TierBindingConfig) -> TierBindingInfo {
    TierBindingInfo {
        tier,
        primary: TierBindingTarget {
            provider_id: ProviderId::new(&cfg.primary.provider_id),
            model_id: cfg.primary.model_id.clone(),
            default_thinking: cfg.primary.default_thinking,
        },
        fallback: cfg.fallback.as_ref().map(|f| TierBindingTarget {
            provider_id: ProviderId::new(&f.provider_id),
            model_id: f.model_id.clone(),
            default_thinking: f.default_thinking,
        }),
    }
}

#[cfg(test)]
mod tests;
