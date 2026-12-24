//! CLI 服务配置与供应商装配（W11）/ CLI service config and provider assembly (W11).

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

use harness_providers::{
    AgyBridge, AgyBridgeConfig, AnthropicConfig, AnthropicProvider, ChatCompletionsConfig, ChatCompletionsDialect,
    ChatCompletionsProvider, ClaudeBridge, ClaudeBridgeConfig, RequestProvider, ResponsesProvider,
};
use harness_server::{
    replay::Dispatcher,
    runtime_bridge::{ProviderEntry, ProviderRegistry},
};
use harness_types::{
    ids::ProviderId,
    tiers::{ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
};
use serde::{Deserialize, Serialize};

pub use harness_providers::catalog::ProviderConfig;

/// 单个档位绑定目标配置 / Tier binding target config.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierBindingTargetConfig {
    pub provider_id: String,
    pub model_id: String,
    pub default_thinking: ThinkingLevel,
}

/// 单个档位主备配置 / Primary and optional fallback binding config for a tier.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierBindingConfig {
    pub primary: TierBindingTargetConfig,
    #[serde(default)]
    pub fallback: Option<TierBindingTargetConfig>,
}

/// 四档位绑定总表 / Four-tier binding configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierConfigMap {
    pub low: TierBindingConfig,
    pub med: TierBindingConfig,
    pub high: TierBindingConfig,
    pub xhigh: TierBindingConfig,
}

/// 局域网入口配置（默认关闭）/ LAN ingress configuration, off by default.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LanConfig {
    /// 是否在回环之外再监听局域网地址 / Also listen on LAN addresses besides loopback.
    #[serde(default)]
    pub enabled: bool,
    /// 显式局域网 IPv4；为空时自动探测 / Explicit LAN IPv4 addresses; auto-detected when empty.
    #[serde(default)]
    pub addresses: Vec<String>,
}

/// 解析生效的局域网监听地址：CLI > 配置，显式 > 自动探测；只接受 RFC1918 私网地址。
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
    // 保留顺序：探测优先级或 --lan-address 的参数顺序，只按首次出现去重
    // Keep order: detection priority or the --lan-address argument order; dedupe by first appearance.
    let mut seen = std::collections::BTreeSet::new();
    addresses.retain(|ip| seen.insert(*ip));
    if addresses.len() > 8 {
        return Err("too many LAN addresses".to_owned());
    }
    Ok(addresses)
}

/// CLI serve 完整配置 / Complete configuration for harness serve.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    /// AGY 模型容量覆盖 / AGY model context capacity overrides.
    #[serde(default)]
    pub agy_context_windows: std::collections::BTreeMap<String, u64>,
    /// AGY 本地 Gemini 原生网关地址（未设置时读 HARNESS_AGY_GATEWAY_URL / AGY_GW_PORT 或默认 http://127.0.0.1:8790）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_gateway_url: Option<String>,
    /// 本地模型能力覆盖（按 provider_id -> model_id 索引）/ Local model capability overrides.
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
        let providers = vec![
            ProviderConfig {
                id: "workbuddy".into(),
                kind: "chat_completions".into(),
                base_url: "http://127.0.0.1:8788/v1".into(),
                api_key_env: "HARNESS_KEY_WORKBUDDY".into(),
                models: caps.provider_wire_models("workbuddy"),
                ..Default::default()
            },
            ProviderConfig {
                id: "deepseek".into(),
                kind: "deepseek".into(),
                base_url: "https://api.deepseek.com".into(),
                api_key_env: "HARNESS_KEY_DEEPSEEK".into(),
                models: caps.provider_wire_models("deepseek"),
                ..Default::default()
            },
            ProviderConfig {
                id: "command".into(),
                kind: "chat_completions".into(),
                base_url: "https://api.commandcode.ai/provider/v1".into(),
                api_key_env: "HARNESS_KEY_COMMAND".into(),
                models: caps.provider_wire_models("command"),
                ..Default::default()
            },
            ProviderConfig {
                id: "moyuu".into(),
                kind: "responses".into(),
                base_url: "https://moyuu.cc/v1".into(),
                api_key_env: "HARNESS_KEY_MOYUU".into(),
                models: caps.provider_wire_models("moyuu"),
                ..Default::default()
            },
            ProviderConfig {
                id: "claude-bridge".into(),
                kind: "claude-bridge".into(),
                base_url: "cli://claude".into(),
                api_key_env: String::new(),
                models: caps.provider_wire_models("claude-bridge"),
                ..Default::default()
            },
            ProviderConfig {
                id: "agy".into(),
                kind: "agy".into(),
                base_url: "cli://agy".into(),
                api_key_env: String::new(),
                models: caps.provider_wire_models("agy"),
                ..Default::default()
            },
        ];
        Self {
            agy_context_windows: std::collections::BTreeMap::new(),
            agy_gateway_url: None,
            model_overrides: std::collections::BTreeMap::new(),
            decision_api: Default::default(),
            providers,
            tiers: serde_json::from_str(r#"{"low":{"primary":{"provider_id":"claude-bridge","model_id":"claude-haiku-5-5","default_thinking":"off"},"fallback":null},"med":{"primary":{"provider_id":"claude-bridge","model_id":"claude-sonnet-5-5","default_thinking":"medium"},"fallback":{"provider_id":"agy","model_id":"gemini-4-hydrogen","default_thinking":"high"}},"high":{"primary":{"provider_id":"claude-bridge","model_id":"claude-opus-5-5","default_thinking":"high"},"fallback":null},"xhigh":{"primary":{"provider_id":"claude-bridge","model_id":"claude-opus-5-5","default_thinking":"xhigh"},"fallback":null}}"#).expect("builtin tiers"),
            web_dist: None,
            lan: LanConfig::default(),
            background_on_session_end: Default::default(),
        }
    }
}

/// The low tier shipped before, and what the schema 18 migration installs. Few people run its bridge.
fn retired_low_tier() -> serde_json::Value {
    serde_json::json!({"primary":{"provider_id":"workbuddy","model_id":"deepseek-v4.1-flash","default_thinking":"off"},"fallback":null})
}

impl AppConfig {
    /// 出过厂的默认档位（旧的在前），作为 config 档位同步的基线 / Every tier default ever shipped, older ones first: the baseline for config tier sync.
    pub fn builtin_tier_bindings() -> Vec<TierBindingInfo> {
        let retired = serde_json::from_value(retired_low_tier()).expect("retired tier");
        let mut shipped = vec![to_binding(Tier::Low, &retired)];
        shipped.extend(Self::default().to_tier_bindings());
        shipped
    }

    /// 显式保存监听地址，保留其他配置与未知字段 / Explicitly save listeners, preserving other and unknown fields.
    pub fn save_lan(path: &Path, addresses: &[Ipv4Addr]) -> Result<(), Box<dyn std::error::Error>> {
        let mut value = if path.is_file() {
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path)?)?
        } else {
            serde_json::to_value(Self::default())?
        };
        if !value.is_object() {
            return Err("config must be an object".into());
        }
        value["lan"] = serde_json::json!({"enabled": !addresses.is_empty(), "addresses": addresses.iter().map(ToString::to_string).collect::<Vec<_>>()});
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&value)?)?;
        Ok(())
    }

    /// 从 JSON 文件读取配置；若未指定且默认路径不存在则返回内置默认配置。
    /// Load JSON config from path; returns default config when default file is absent.
    pub fn load(explicit_path: Option<&Path>, auth_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let path = explicit_path.map(Path::to_path_buf).unwrap_or_else(|| auth_dir.join("config.json"));
        if !path.is_file() && explicit_path.is_none() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)?;
        let mut value: serde_json::Value = serde_json::from_str(&text)?;
        if !value.is_object() {
            return Err("config must be an object".into());
        }
        let version = value["schema_version"].as_u64().unwrap_or(0);
        if version < 17 {
            // 先完整备份，保留 LAN 和未知字段；仅执行一次 / Back up first, preserve LAN/unknown fields, migrate once.
            let backup = path.with_file_name("config.json.bak-w16d");
            if !backup.exists() {
                std::fs::copy(&path, backup)?;
            }
            let defaults = serde_json::to_value(Self::default())?;
            let mut providers = value["providers"].as_array().cloned().unwrap_or_default();
            // Keep user protocol, endpoint, key variable and custom model settings.
            for preset in defaults["providers"].as_array().unwrap() {
                if !providers.iter().any(|p| p["id"] == preset["id"]) {
                    providers.push(preset.clone());
                }
            }
            value["providers"] = serde_json::json!(providers);
            for tier in ["low", "med", "high", "xhigh"] {
                if value["tiers"][tier].is_null() {
                    value["tiers"][tier] = defaults["tiers"][tier].clone();
                }
            }
            value["schema_version"] = serde_json::json!(17);
            std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
        }
        if version < 18 {
            let backup = path.with_file_name("config.json.bak-w16d-v18");
            if !backup.exists() {
                std::fs::write(&backup, &text)?;
            }
            let defaults = serde_json::to_value(Self::default())?;
            let providers = value["providers"].as_array_mut().ok_or("providers must be an array")?;
            if !providers.iter().any(|p| p["id"] == "workbuddy") {
                providers.push(
                    defaults["providers"].as_array().unwrap().iter().find(|p| p["id"] == "workbuddy").unwrap().clone(),
                );
            }
            let low = &value["tiers"]["low"]["primary"];
            if low
                == &serde_json::json!({"provider_id":"command","model_id":"deepseek/deepseek-v4.1-flash","default_thinking":"off"})
                && value["tiers"]["low"]["fallback"].is_null()
            {
                value["tiers"]["low"] = retired_low_tier();
            }
            value["schema_version"] = serde_json::json!(18);
            std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
        }
        if version < 19 {
            let backup = path.with_file_name("config.json.bak-w16d-v19");
            if !backup.exists() {
                std::fs::write(&backup, &text)?;
            }
            // 一次性迁移要一直得到同样的结果，不能跟着现行别名表变 / Frozen: a one-time migration must not follow later alias changes.
            let canonical = |raw: &str| match raw.strip_prefix("claude/").unwrap_or(raw) {
                "haiku" => Some("claude-haiku-5-5"),
                "opus" => Some("claude-opus-5-5"),
                "sonnet" => Some("claude-sonnet-5-5"),
                "fable" => Some("claude-fable-5-2"),
                _ => None,
            };
            for provider in value["providers"].as_array_mut().into_iter().flatten() {
                if provider["kind"].as_str().is_some_and(|k| k.starts_with("claude")) {
                    for model in provider["models"].as_array_mut().into_iter().flatten() {
                        if let Some(id) = model.as_str().and_then(canonical) {
                            *model = serde_json::json!(id);
                        }
                    }
                }
            }
            for tier in ["low", "med", "high", "xhigh"] {
                for kind in ["primary", "fallback"] {
                    let target = &mut value["tiers"][tier][kind];
                    if target["provider_id"] == "claude-bridge" {
                        if let Some(id) = target["model_id"].as_str().and_then(canonical) {
                            target["model_id"] = serde_json::json!(id);
                        }
                    }
                }
            }
            value["schema_version"] = serde_json::json!(19);
            std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
        }
        if version < 20 {
            let backup = path.with_file_name("config.json.bak-decision-v20");
            if !backup.exists() {
                std::fs::write(&backup, &text)?;
            }
            if value["decision_api"].is_null() {
                value["decision_api"] = serde_json::to_value(harness_providers::decision::DecisionConfig::default())?;
            }
            value["schema_version"] = serde_json::json!(20);
            std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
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

    /// 装配供应商注册表（从环境变量读取 API Key，缺失时不崩溃，仅标记未配置）。
    /// Build ProviderRegistry by reading API keys from env vars; missing keys do not panic.
    pub fn build_registry(&self, dispatcher: Dispatcher) -> Arc<ProviderRegistry> {
        self.build_registry_for_data(dispatcher, None)
    }

    /// 仅正式服务传入自身数据目录，测试/未知归属默认不清理。/ Serve supplies its data directory; unknown ownership never permits cleanup.
    pub fn build_registry_for_data(&self, dispatcher: Dispatcher, data: Option<PathBuf>) -> Arc<ProviderRegistry> {
        let image_store = dispatcher.commit(|store| Ok(store.clone())).ok();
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
            if p.kind == "agy" || p.kind == "claude-bridge" || p.kind == "claude" {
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
                harness_providers::catalog::user_key(&p.api_key_env).filter(|v| !v.trim().is_empty())
            };
            let has_key = key.is_some();
            let provider: Option<Arc<dyn RequestProvider>> = key.as_ref().and_then(|api_key| match p.kind.as_str() {
                "anthropic" => {
                    let mut cfg = AnthropicConfig::default();
                    cfg.base_url = p.base_url.clone();
                    cfg.api_key = Some(api_key.clone());
                    Some(Arc::new(AnthropicProvider::new(cfg).with_image_resolver(Arc::new(
                        harness_server::image_resolver::StoreImageResolver(image_store.clone()?),
                    ))) as Arc<dyn RequestProvider>)
                }
                "responses" => {
                    let cfg = p.responses_config(api_key.clone());
                    Some(Arc::new(ResponsesProvider::new(cfg).with_image_resolver(Arc::new(
                        harness_server::image_resolver::StoreImageResolver(image_store.clone()?),
                    ))) as Arc<dyn RequestProvider>)
                }
                "chat_completions" => {
                    let mut cfg = ChatCompletionsConfig::openai();
                    cfg.base_url = p.base_url.clone();
                    cfg.api_key = Some(api_key.clone());
                    Some(Arc::new(ChatCompletionsProvider::new(cfg).with_image_resolver(Arc::new(
                        harness_server::image_resolver::StoreImageResolver(image_store.clone()?),
                    ))) as Arc<dyn RequestProvider>)
                }
                "deepseek" => {
                    let mut cfg = ChatCompletionsConfig::openai();
                    cfg.dialect = ChatCompletionsDialect::DeepSeek;
                    cfg.base_url = p.base_url.clone();
                    cfg.api_key = Some(api_key.clone());
                    Some(Arc::new(ChatCompletionsProvider::new(cfg).with_image_resolver(Arc::new(
                        harness_server::image_resolver::StoreImageResolver(image_store.clone()?),
                    ))) as Arc<dyn RequestProvider>)
                }
                _ => None,
            });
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
mod tests {
    use super::*;

    #[test]
    fn defaults_use_registered_personal_backends_and_saved_models_survive() {
        let cfg = AppConfig::default();
        assert_eq!(
            (&*cfg.tiers.low.primary.provider_id, &*cfg.tiers.low.primary.model_id),
            ("claude-bridge", "claude-haiku-5-5")
        );
        // The default it replaced is still known, so that an upgrade does not read as a config edit.
        let shipped = AppConfig::builtin_tier_bindings();
        assert_eq!((shipped[0].tier, shipped[0].primary.provider_id.as_str()), (Tier::Low, "workbuddy"));
        assert_eq!(shipped[1..], cfg.to_tier_bindings());
        assert_eq!(cfg.tiers.med.primary.provider_id, "claude-bridge");
        assert_eq!(cfg.tiers.high.primary.model_id, "claude-opus-5-5");
        assert_eq!(cfg.tiers.xhigh.primary.default_thinking, ThinkingLevel::XHigh);
        for binding in cfg.to_tier_bindings() {
            for target in std::iter::once(binding.primary).chain(binding.fallback) {
                let provider = cfg.providers.iter().find(|p| p.id == target.provider_id.as_str()).unwrap();
                assert!(
                    provider.models.contains(&target.model_id)
                        || provider.kind == "agy" && provider.models.iter().any(|m| m.starts_with(&target.model_id))
                );
                assert_ne!(provider.id, "openai");
            }
        }
        let mut saved = serde_json::to_value(&cfg).unwrap();
        saved["schema_version"] = serde_json::json!(17);
        saved["tiers"]["med"]["primary"]["model_id"] = serde_json::json!("haiku");
        saved.as_object_mut().unwrap().remove("agy_context_windows");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, saved.to_string()).unwrap();
        let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(loaded.tiers.med.primary.model_id, "claude-haiku-5-5");
        std::fs::write(&path, "not-json").unwrap();
        assert!(AppConfig::load(Some(&path), dir.path()).is_err());
    }

    #[test]
    fn saved_lan_round_trips_without_losing_other_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["future_field"] = serde_json::json!({"keep":true});
        std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
        AppConfig::save_lan(&path, &["10.0.0.2".parse().unwrap()]).unwrap();
        let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(
            resolve_lan_addresses(&loaded.lan, false, &[]).unwrap(),
            vec!["10.0.0.2".parse::<Ipv4Addr>().unwrap()]
        );
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["future_field"], value["future_field"]);
        assert_eq!(saved["providers"], value["providers"]);
        std::fs::write(&path, "invalid JSON").unwrap();
        assert!(AppConfig::save_lan(&path, &[]).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "invalid JSON");
    }
    #[test]
    fn w16d_migration_backs_up_once_and_preserves_unknown_and_lan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut v = serde_json::to_value(AppConfig::default()).unwrap();
        v["lan"] = serde_json::json!({"enabled":true,"addresses":["10.0.0.2"]});
        v["other"] = serde_json::json!({"keep":true});
        v["tiers"]["low"]["primary"]["model_id"] = serde_json::json!("gpt-5");
        let old = serde_json::to_string(&v).unwrap();
        std::fs::write(&path, &old).unwrap();
        let cfg = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(cfg.tiers.low.primary.provider_id, "claude-bridge");
        assert_eq!(cfg.tiers.med.fallback.unwrap().default_thinking, ThinkingLevel::High);
        assert_eq!(std::fs::read_to_string(dir.path().join("config.json.bak-w16d")).unwrap(), old);
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["other"], v["other"]);
        assert_eq!(saved["lan"], v["lan"]);
        AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("config.json.bak-w16d")).unwrap(), old);
    }

    #[test]
    fn w16d_preserves_workbuddy_and_user_referencing_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut v = serde_json::to_value(AppConfig::default()).unwrap();
        v["schema_version"] = serde_json::json!(16);
        v["providers"].as_array_mut().unwrap().push(serde_json::json!({"id":"workbuddy","kind":"chat_completions","base_url":"http://127.0.0.1:8788/v1","api_key_env":"HARNESS_KEY_WORKBUDDY","models":["deepseek-v4.1-flash"]}));
        v["tiers"]["low"]["primary"]["provider_id"] = serde_json::json!("workbuddy");
        v["tiers"]["high"]["fallback"] = v["tiers"]["low"]["primary"].clone();
        std::fs::write(&path, v.to_string()).unwrap();
        let cfg = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert!(cfg.providers.iter().any(|p| p.id == "workbuddy"));
        assert_eq!(cfg.tiers.low.primary.provider_id, "workbuddy");
        assert!(cfg.tiers.low.fallback.is_none());
        assert_eq!(cfg.tiers.high.fallback.unwrap().provider_id, "workbuddy");
    }

    #[test]
    fn lan_is_off_by_default() {
        let cfg = LanConfig::default();
        assert!(!cfg.enabled);
        assert!(resolve_lan_addresses(&cfg, false, &[]).unwrap().is_empty());
        assert!(AppConfig::default().lan.addresses.is_empty());
    }

    #[test]
    fn explicit_addresses_keep_argument_order_and_dedupe_by_first_occurrence() {
        let cfg = LanConfig::default();
        assert_eq!(
            resolve_lan_addresses(
                &cfg,
                true,
                &["10.0.0.5".to_owned(), "192.168.1.6".to_owned(), "10.0.0.5".to_owned(),],
            )
            .unwrap(),
            vec![Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(192, 168, 1, 6)]
        );
        // 配置里的顺序同样保留，绝不被排序 / Config order is preserved too, never sorted.
        let cfg = LanConfig { enabled: true, addresses: vec!["172.16.5.4".to_owned(), "192.168.1.6".to_owned()] };
        assert_eq!(
            resolve_lan_addresses(&cfg, false, &[]).unwrap(),
            vec![Ipv4Addr::new(172, 16, 5, 4), Ipv4Addr::new(192, 168, 1, 6)]
        );
    }

    #[test]
    fn explicit_lan_addresses_must_be_private_and_non_loopback() {
        let cfg = LanConfig::default();
        for bad in ["127.0.0.1", "8.8.8.8", "0.0.0.0", "not-an-ip", "::1"] {
            assert!(resolve_lan_addresses(&cfg, true, &[bad.to_owned()]).is_err(), "{bad}");
        }
        let ips = resolve_lan_addresses(&cfg, true, &["192.168.1.6".into(), "192.168.1.6".into()]).unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(192, 168, 1, 6)]);
        // 配置里的地址也接受，但必须显式开启 / Config addresses need the switch too.
        let disabled = LanConfig { enabled: false, addresses: vec!["10.0.0.5".into()] };
        assert!(resolve_lan_addresses(&disabled, false, &[]).unwrap().is_empty());
        let enabled = LanConfig { enabled: true, addresses: vec!["10.0.0.5".into()] };
        assert_eq!(resolve_lan_addresses(&enabled, false, &[]).unwrap(), vec![Ipv4Addr::new(10, 0, 0, 5)]);
    }

    #[test]
    fn workbuddy_migration_preserves_custom_thinking_and_fallback() {
        for (thinking, fallback, expected) in
            [("off", false, "workbuddy"), ("high", false, "command"), ("off", true, "command")]
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut value = serde_json::to_value(AppConfig::default()).unwrap();
            value["schema_version"] = serde_json::json!(17);
            value["tiers"]["low"] = serde_json::json!({"primary":{"provider_id":"command","model_id":"deepseek/deepseek-v4.1-flash","default_thinking":thinking},"fallback":if fallback {serde_json::json!({"provider_id":"custom","model_id":"custom-model","default_thinking":"high"})}else{serde_json::Value::Null}});
            std::fs::write(&path, value.to_string()).unwrap();
            let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
            assert_eq!(loaded.tiers.low.primary.provider_id, expected);
            assert_eq!(
                loaded.tiers.low.primary.default_thinking,
                if thinking == "high" { ThinkingLevel::High } else { ThinkingLevel::Off }
            );
            assert_eq!(loaded.tiers.low.fallback.is_some(), fallback);
        }
    }
}
