//! Router and context configurations.

use std::collections::BTreeMap;

use harness_runtime::{ContextAssemblyConfig, TierRouterConfig};
use harness_types::features::ContextLimits;
use harness_types::{ModelPoolItem, ProviderId, SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};

struct TestModel {
    provider: &'static str,
    id: &'static str,
    alias: &'static str,
    thinking: ThinkingLevel,
    vision: bool,
    window: u64,
    max_output: u64,
}

const fn model(
    (provider, id, alias): (&'static str, &'static str, &'static str),
    thinking: ThinkingLevel,
    vision: bool,
    window: u64,
    max_output: u64,
) -> TestModel {
    TestModel { provider, id, alias, thinking, vision, window, max_output }
}

/// Binds the tiers from low to xhigh to `models` in this order. The pool offers the same models.
fn router(session_id: SessionId, baseline_tier: Tier, models: &[TestModel; 4]) -> TierRouterConfig {
    TierRouterConfig {
        session_id,
        baseline_tier,
        tier_bindings: [Tier::Low, Tier::Med, Tier::High, Tier::XHigh]
            .into_iter()
            .zip(models)
            .map(|(tier, model)| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new(model.provider),
                    model_id: model.id.to_owned(),
                    default_thinking: model.thinking,
                },
                fallback: None,
            })
            .collect(),
        enabled_pool: models
            .iter()
            .map(|model| ModelPoolItem {
                provider_id: ProviderId::new(model.provider),
                model_id: model.id.to_owned(),
                alias: model.alias.to_owned(),
                default_thinking: model.thinking,
                supports_vision: model.vision,
                context_window: model.window,
                max_output_tokens: model.max_output,
            })
            .collect(),
    }
}

/// Session "sess-test" with small models of agy and large ones of claude.
pub fn agy_claude_router(baseline_tier: Tier) -> TierRouterConfig {
    use ThinkingLevel::{High, Medium, Off, XHigh};
    let models = [
        model(("agy", "gemini-flash", "agy/flash"), Off, false, 128_000, 8_192),
        model(("agy", "4h", "agy/4h"), Medium, true, 200_000, 16_384),
        model(("claude", "opus", "claude/opus"), High, true, 200_000, 16_384),
        model(("claude", "fable", "claude/fable"), XHigh, true, 200_000, 32_768),
    ];
    router(SessionId::new("sess-test"), baseline_tier, &models)
}

/// All tiers on one provider, baseline med.
pub fn one_provider_router(session_id: &SessionId) -> TierRouterConfig {
    use ThinkingLevel::{High, Medium, Off, XHigh};
    let models = [
        model(("test-provider", "claude-haiku-4", "low"), Off, false, 200_000, 8_192),
        model(("test-provider", "claude-sonnet-4", "work"), Medium, true, 200_000, 16_384),
        model(("test-provider", "claude-opus-4", "high"), High, true, 200_000, 16_384),
        model(("test-provider", "claude-opus-4-xhigh", "xhigh"), XHigh, true, 200_000, 32_768),
    ];
    router(session_id.clone(), Tier::Med, &models)
}

/// The two highest tiers are the same model with different thinking levels.
pub fn shared_opus_router(session_id: &str, baseline_tier: Tier) -> TierRouterConfig {
    use ThinkingLevel::{High, Medium, Off, XHigh};
    let models = [
        model(("agy", "flash", "agy/flash"), Off, false, 128_000, 8_192),
        model(("claude", "sonnet", "claude/sonnet"), Medium, true, 200_000, 16_384),
        model(("claude", "opus", "claude/opus"), High, true, 200_000, 16_384),
        model(("claude", "opus", "claude/opus"), XHigh, true, 200_000, 16_384),
    ];
    let mut config = router(SessionId::new(session_id), baseline_tier, &models);
    config.enabled_pool.pop();
    config
}

pub fn test_context_config(model_window: u64, limits: ContextLimits) -> ContextAssemblyConfig {
    let mut tier_models = BTreeMap::new();
    tier_models.insert(Tier::Med, vec!["work".to_string()]);
    tier_models.insert(Tier::High, vec!["high".to_string()]);
    let config = ContextAssemblyConfig::new("LAYER1: Follow strict workspace safety & minimal diffs.")
        .with_model_window(model_window)
        .with_max_output_reserve(2_000)
        .with_limits(limits)
        .with_directory_tree("crates/\n  context/\n  runtime/\n  store/")
        .with_mcp_skills_index(vec!["fs.read".to_string(), "fs.edit".to_string()])
        .with_auto_handoff_on_force(false);
    ContextAssemblyConfig {
        project_instructions: "AGENTS.md: Rust monorepo using harness-store & harness-runtime.".into(),
        available_tier_models: tier_models,
        ..config
    }
}
