//! CLI 服务配置与供应商装配（W11）/ CLI service config and provider assembly (W11).

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use harness_providers::{
    AgyBridge, AgyBridgeConfig, AnthropicConfig, AnthropicProvider, ChatCompletionsConfig,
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

/// CLI serve 完整配置 / Complete configuration for harness serve.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub providers: Vec<ProviderConfig>,
    pub tiers: TierConfigMap,
    #[serde(default)]
    pub web_dist: Option<PathBuf>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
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
                    models: vec!["deepseek-chat".to_owned(), "deepseek-reasoner".to_owned()],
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
                        "argon-4-high".to_owned(),
                    ],
                },
            ],
            tiers: TierConfigMap {
                low: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "deepseek".to_owned(),
                        model_id: "deepseek-chat".to_owned(),
                        default_thinking: ThinkingLevel::Off,
                    },
                    fallback: None,
                },
                med: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "anthropic".to_owned(),
                        model_id: "claude-sonnet-4-5".to_owned(),
                        default_thinking: ThinkingLevel::Medium,
                    },
                    fallback: None,
                },
                high: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "anthropic".to_owned(),
                        model_id: "claude-opus-4-5".to_owned(),
                        default_thinking: ThinkingLevel::High,
                    },
                    fallback: None,
                },
                xhigh: TierBindingConfig {
                    primary: TierBindingTargetConfig {
                        provider_id: "openai".to_owned(),
                        model_id: "gpt-5".to_owned(),
                        default_thinking: ThinkingLevel::XHigh,
                    },
                    fallback: None,
                },
            },
            web_dist: None,
        }
    }
}

impl AppConfig {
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
        let registry = Arc::new(ProviderRegistry::new(dispatcher));
        let agy_bridge = Arc::new(AgyBridge::new(AgyBridgeConfig::default()));
        registry.set_agy_bridge(agy_bridge);
        for p in &self.providers {
            if p.kind == "agy" {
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
