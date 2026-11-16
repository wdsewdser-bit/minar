//! CLI 服务配置与供应商装配（W11）/ CLI service config and provider assembly (W11).

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

use harness_providers::{
    AgyBridge, AgyBridgeConfig, AnthropicConfig, AnthropicProvider, ChatCompletionsConfig,
    ClaudeBridge, ClaudeBridgeConfig,
    ChatCompletionsDialect, ChatCompletionsProvider, RequestProvider, ResponsesConfig,
    ResponsesProvider,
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

/// 单个供应商配置（仅保存环境变量名，不保存密钥明文）/ Provider config (stores env var name, never raw secret).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    /// "anthropic" | "responses" | "chat_completions" | "deepseek"
    pub kind: String,
    pub base_url: String,
    pub api_key_env: String,
    pub models: Vec<String>,
}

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
    let explicit: &[String] = if cli_addresses.is_empty() {
        &config.addresses
    } else {
        cli_addresses
    };
    let mut addresses = Vec::new();
    if explicit.is_empty() {
        addresses.extend(harness_server::lan::local_ipv4_addresses());
        if addresses.is_empty() {
            return Err("no private IPv4 address found; pass --lan-address 192.168.x.x".to_owned());
        }
    } else {
        for raw in explicit {
            let ip: Ipv4Addr = raw
                .trim()
                .parse()
                .map_err(|_| format!("invalid LAN address: {raw}"))?;
            if ip.is_loopback() || !ip.is_private() {
                return Err(format!(
                    "LAN address must be a private non-loopback IPv4: {raw}"
                ));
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
    pub providers: Vec<ProviderConfig>,
    pub tiers: TierConfigMap,
    #[serde(default)]
    pub web_dist: Option<PathBuf>,
    #[serde(default)]
    pub lan: LanConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            agy_context_windows: std::collections::BTreeMap::new(),
            providers: vec![
                ProviderConfig {
                    id: "anthropic".to_owned(),
                    kind: "anthropic".to_owned(),
                    base_url: "https://api.anthropic.com".to_owned(),
                    api_key_env: "ANTHROPIC_API_KEY".to_owned(),
                    models: vec![
                        "claude-haiku-4-5".to_owned(),
                        "claude-sonnet-4-5".to_owned(),
                        "claude-opus-4-5".to_owned(),
                    ],
                },
                ProviderConfig {
                    id: "openai".to_owned(),
                    kind: "responses".to_owned(),
                    base_url: "https://api.openai.com".to_owned(),
                    api_key_env: "OPENAI_API_KEY".to_owned(),
                    models: vec!["gpt-5".to_owned(), "gpt-5-mini".to_owned()],
                },
                ProviderConfig {
                    id: "deepseek".to_owned(),
                    kind: "deepseek".to_owned(),
                    base_url: "https://api.deepseek.com".to_owned(),
                    api_key_env: "DEEPSEEK_API_KEY".to_owned(),
                    models: vec!["ds4.1-flash".to_owned(), "deepseek-chat".to_owned(), "deepseek-reasoner".to_owned()],
                },
                ProviderConfig {
                    id: "claude-bridge".to_owned(),
                    kind: "claude-bridge".to_owned(),
                    base_url: "cli://claude".to_owned(),
                    api_key_env: String::new(),
                    models: vec![
                        "haiku".to_owned(),
                        "sonnet".to_owned(),
                        "opus".to_owned(),
                        "claude-haiku-5-5".to_owned(),
                        "claude-sonnet-5-5".to_owned(),
                        "claude-opus-5-5".to_owned(),
                        "claude-fable-5-2".to_owned(),
                    ],
                },
                ProviderConfig {
                    id: "agy".to_owned(),
                    kind: "agy".to_owned(),
                    base_url: "cli://agy".to_owned(),
                    api_key_env: String::new(),
                    models: vec![
                        "gemini-4-hydrogen-low".to_owned(),
                        "gemini-4-hydrogen-medium".to_owned(),
                        "gemini-4-hydrogen-high".to_owned(),
                        "gemini-4-helium-high".to_owned(),
                        "gemini-4-argon-medium".to_owned(),
                    ],
                },
            ],
            tiers: TierConfigMap {
                low: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "deepseek".to_owned(),
                        model_id: "ds4.1-flash".to_owned(),
                        default_thinking: ThinkingLevel::Off,
                    },
                    fallback: None,
                },
                med: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "claude-bridge".to_owned(),
                        model_id: "claude-sonnet-5-5".to_owned(),
                        default_thinking: ThinkingLevel::Medium,
                    },
                    fallback: Some(TierBindingTargetConfig {
                        provider_id: "agy".to_owned(),
                        model_id: "gemini-4-hydrogen-high".to_owned(),
                        default_thinking: ThinkingLevel::Medium,
                    }),
                },
                high: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "claude-bridge".to_owned(),
                        model_id: "claude-opus-5-5".to_owned(),
                        default_thinking: ThinkingLevel::High,
                    },
                    fallback: Some(TierBindingTargetConfig {
                        provider_id: "agy".to_owned(),
                        model_id: "gemini-4-argon-medium".to_owned(),
                        default_thinking: ThinkingLevel::High,
                    }),
                },
                xhigh: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "claude-bridge".to_owned(),
                        model_id: "claude-opus-5-5".to_owned(),
                        default_thinking: ThinkingLevel::XHigh,
                    },
                    fallback: None,
                },
            },
            web_dist: None,
            lan: LanConfig::default(),
        }
    }
}

impl AppConfig {
    /// 显式保存监听地址，保留其他配置与未知字段 / Explicitly save listeners, preserving other and unknown fields.
    pub fn save_lan(path: &Path, addresses: &[Ipv4Addr]) -> Result<(), Box<dyn std::error::Error>> {
        let mut value = if path.is_file() { serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path)?)? }
            else { serde_json::to_value(Self::default())? };
        if !value.is_object() { return Err("config must be an object".into()); }
        value["lan"] = serde_json::json!({"enabled": !addresses.is_empty(), "addresses": addresses.iter().map(ToString::to_string).collect::<Vec<_>>()});
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(path, serde_json::to_string_pretty(&value)?)?;
        Ok(())
    }

    /// 从 JSON 文件读取配置；若未指定且默认路径不存在则返回内置默认配置。
    /// Load JSON config from path; returns default config when default file is absent.
    pub fn load(explicit_path: Option<&Path>, auth_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        if let Some(p) = explicit_path {
            let text = std::fs::read_to_string(p)?;
            return Ok(serde_json::from_str(&text)?);
        }
        let default_path = auth_dir.join("config.json");
        if default_path.is_file() {
            let text = std::fs::read_to_string(&default_path)?;
            return Ok(serde_json::from_str(&text)?);
        }
        Ok(Self::default())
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
        let registry = Arc::new(ProviderRegistry::new(dispatcher));
        let agy_bridge = Arc::new(AgyBridge::new(AgyBridgeConfig {
            context_windows: self.agy_context_windows.clone(),
            agent_owner: data,
            ..AgyBridgeConfig::default()
        }));
        registry.set_agy_bridge(agy_bridge);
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
                std::env::var(&p.api_key_env)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            };
            let has_key = key.is_some();
            let provider: Option<Arc<dyn RequestProvider>> = key.as_ref().and_then(|api_key| {
                match p.kind.as_str() {
                    "anthropic" => {
                        let mut cfg = AnthropicConfig::default();
                        cfg.base_url = p.base_url.clone();
                        cfg.api_key = Some(api_key.clone());
                        Some(Arc::new(AnthropicProvider::new(cfg)) as Arc<dyn RequestProvider>)
                    }
                    "responses" => {
                        let mut cfg = ResponsesConfig::default();
                        cfg.base_url = p.base_url.clone();
                        cfg.api_key = Some(api_key.clone());
                        Some(Arc::new(ResponsesProvider::new(cfg)) as Arc<dyn RequestProvider>)
                    }
                    "chat_completions" => {
                        let mut cfg = ChatCompletionsConfig::openai();
                        cfg.base_url = p.base_url.clone();
                        cfg.api_key = Some(api_key.clone());
                        Some(Arc::new(ChatCompletionsProvider::new(cfg)) as Arc<dyn RequestProvider>)
                    }
                    "deepseek" => {
                        let mut cfg = ChatCompletionsConfig::openai();
                        cfg.dialect = ChatCompletionsDialect::DeepSeek;
                        cfg.base_url = p.base_url.clone();
                        cfg.api_key = Some(api_key.clone());
                        Some(Arc::new(ChatCompletionsProvider::new(cfg)) as Arc<dyn RequestProvider>)
                    }
                    _ => None,
                }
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
        assert_eq!(cfg.tiers.low.primary.model_id, "ds4.1-flash");
        assert_eq!(cfg.tiers.med.primary.provider_id, "claude-bridge");
        assert_eq!(cfg.tiers.high.primary.model_id, "claude-opus-5-5");
        assert_eq!(cfg.tiers.xhigh.primary.default_thinking, ThinkingLevel::XHigh);
        for binding in cfg.to_tier_bindings() {
            for target in std::iter::once(binding.primary).chain(binding.fallback) {
                let provider = cfg.providers.iter().find(|p| p.id == target.provider_id.as_str()).unwrap();
                assert!(provider.models.contains(&target.model_id));
                assert_ne!(provider.id, "openai");
            }
        }
        let mut saved = serde_json::to_value(&cfg).unwrap();
        saved["tiers"]["med"]["primary"]["model_id"] = serde_json::json!("claude-sonnet-4-5");
        saved.as_object_mut().unwrap().remove("agy_context_windows");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, saved.to_string()).unwrap();
        let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(loaded.tiers.med.primary.model_id, "claude-sonnet-4-5");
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
        assert_eq!(resolve_lan_addresses(&loaded.lan, false, &[]).unwrap(), vec!["10.0.0.2".parse::<Ipv4Addr>().unwrap()]);
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["future_field"], value["future_field"]);
        assert_eq!(saved["providers"], value["providers"]);
        std::fs::write(&path, "invalid JSON").unwrap();
        assert!(AppConfig::save_lan(&path, &[]).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "invalid JSON");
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
                &[
                    "10.0.0.5".to_owned(),
                    "192.168.1.6".to_owned(),
                    "10.0.0.5".to_owned(),
                ],
            )
            .unwrap(),
            vec![
                Ipv4Addr::new(10, 0, 0, 5),
                Ipv4Addr::new(192, 168, 1, 6)
            ]
        );
        // 配置里的顺序同样保留，绝不被排序 / Config order is preserved too, never sorted.
        let cfg = LanConfig {
            enabled: true,
            addresses: vec!["172.16.5.4".to_owned(), "192.168.1.6".to_owned()],
        };
        assert_eq!(
            resolve_lan_addresses(&cfg, false, &[]).unwrap(),
            vec![
                Ipv4Addr::new(172, 16, 5, 4),
                Ipv4Addr::new(192, 168, 1, 6)
            ]
        );
    }

    #[test]
    fn explicit_lan_addresses_must_be_private_and_non_loopback() {
        let cfg = LanConfig::default();
        for bad in ["127.0.0.1", "8.8.8.8", "0.0.0.0", "not-an-ip", "::1"] {
            assert!(
                resolve_lan_addresses(&cfg, true, &[bad.to_owned()]).is_err(),
                "{bad}"
            );
        }
        let ips =
            resolve_lan_addresses(&cfg, true, &["192.168.1.6".into(), "192.168.1.6".into()]).unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(192, 168, 1, 6)]);
        // 配置里的地址也接受，但必须显式开启 / Config addresses need the switch too.
        let disabled = LanConfig {
            enabled: false,
            addresses: vec!["10.0.0.5".into()],
        };
        assert!(resolve_lan_addresses(&disabled, false, &[]).unwrap().is_empty());
        let enabled = LanConfig {
            enabled: true,
            addresses: vec!["10.0.0.5".into()],
        };
        assert_eq!(
            resolve_lan_addresses(&enabled, false, &[]).unwrap(),
            vec![Ipv4Addr::new(10, 0, 0, 5)]
        );
    }
}
