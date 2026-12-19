//! 四档位路由器：基准档位、显式模型/思考越级与 `duration: "turn"` 自动弹回（SPEC 0.6, 1.8, 3.1）。
//! Four-tier model router: baseline tier, explicit model/thinking overrides, and automatic turn-end revert.

use std::collections::BTreeMap;

use harness_types::{
    ModelPoolItem, ModelSelector, OverrideDuration, PersistentEvent, ProviderId, RejectionCode,
    RejectionError, RequestCapabilities, SessionId, ThinkingLevel, Tier, TierBindingInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use std::sync::Arc;

use crate::cache_guard::{
    CacheDowngradeEvent, CacheInvalidationGuard, CapabilityDowngradeStore, PersistDowngradeTask,
};

/// 大上下文窗口下触发「影子会诊注入」的 Token 阈值（SPEC 0.6）。
/// Context window token threshold above which cross-model or non-lossless turn overrides
/// switch to `ShadowConsultAndInject` instead of in-place switching (SPEC 0.6).
pub const SHADOW_CONSULT_WINDOW_THRESHOLD: u64 = 4_000;

/// 持久切换时建议先做 `Skeletal Handoff` 脱水的 Token 阈值（SPEC 0.6）。
/// Context window token threshold above which a cache-invalidating `Pinned` switch
/// requests a `Skeletal Handoff` (SPEC 0.6).
pub const PINNED_HANDOFF_WINDOW_THRESHOLD: u64 = 15_000;

/// 解析后的具体模型与思考目标 / Resolved provider, model, tier, and thinking target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelTarget {
    pub tier: Tier,
    pub provider_id: ProviderId,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub thinking: ThinkingLevel,
}

/// 越级请求执行方式（SPEC 0.6 三级平衡）/ Routing execution mode for an override (SPEC 0.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    /// 原位切换（同模型无损切思考、小窗口 $< 4\text{k}$ 或持久切换）/ Direct in-place switch.
    InPlace,
    /// 影子会诊注入（保护主线 $> 4\text{k}$ 热缓存不失效）/ Sidecar consult preserving main cache.
    ShadowConsultAndInject,
}

/// 应用一次越级/切换后的结果 / Result of applying a `ModelSelector` override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverrideOutcome {
    pub previous: ResolvedModelTarget,
    pub active: ResolvedModelTarget,
    pub duration: OverrideDuration,
    pub routing_mode: RoutingMode,
    pub requires_skeletal_handoff: bool,
    pub replaced_existing_override: bool,
    pub event: PersistentEvent,
}

/// 归还档位（步骤结束或回合结束）时的结果 / Result of reverting a temporary override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevertOutcome {
    pub reverted: bool,
    pub from: ResolvedModelTarget,
    pub to: ResolvedModelTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<PersistentEvent>,
}

/// 初始化 `TierRouter` 时的错误 / Initialization errors for `TierRouter`.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TierRouterError {
    #[error("missing binding for baseline tier {0:?}")]
    MissingBaselineBinding(Tier),
}

/// `TierRouter` 初始化配置 / Configuration for constructing a `TierRouter`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierRouterConfig {
    pub session_id: SessionId,
    pub baseline_tier: Tier,
    pub tier_bindings: Vec<TierBindingInfo>,
    pub enabled_pool: Vec<ModelPoolItem>,
}

/// 四档位路由器（无 `'a` 生命周期）/ Four-tier model & thinking router.
#[derive(Clone, Debug)]
pub struct TierRouter {
    session_id: SessionId,
    baseline: ResolvedModelTarget,
    // A catalog refresh must not turn an explicit selection into a tier binding,
    // even when both currently resolve to the very same model.
    explicit_model: bool,
    explicit_thinking: bool,
    active: ResolvedModelTarget,
    active_override_duration: Option<OverrideDuration>,
    active_override_lossless_in_place: bool,
    tier_bindings: BTreeMap<Tier, TierBindingInfo>,
    enabled_pool: Vec<ModelPoolItem>,
    cache_guard: CacheInvalidationGuard,
}

impl TierRouter {
    /// 根据基准档位、四档绑定与已启用模型池构建路由器。
    /// Construct a `TierRouter` from baseline tier, tier bindings, and enabled model pool.
    pub fn new(config: TierRouterConfig) -> Result<Self, TierRouterError> {
        Self::new_with_guard(config, CacheInvalidationGuard::new())
    }

    /// 使用预加载的 `CacheInvalidationGuard` 构建路由器（支持跨会话降级持久化）。
    /// Construct a `TierRouter` with a pre-loaded `CacheInvalidationGuard`.
    pub fn new_with_guard(
        config: TierRouterConfig,
        cache_guard: CacheInvalidationGuard,
    ) -> Result<Self, TierRouterError> {
        let mut tier_bindings = BTreeMap::new();
        for info in config.tier_bindings {
            tier_bindings.insert(info.tier, info);
        }

        let baseline_binding = tier_bindings.get(&config.baseline_tier).ok_or(
            TierRouterError::MissingBaselineBinding(config.baseline_tier),
        )?;

        let alias = config
            .enabled_pool
            .iter()
            .find(|item| {
                item.provider_id == baseline_binding.primary.provider_id
                    && item.model_id == baseline_binding.primary.model_id
            })
            .map(|item| item.alias.clone());

        let baseline = ResolvedModelTarget {
            tier: config.baseline_tier,
            provider_id: baseline_binding.primary.provider_id.clone(),
            model_id: baseline_binding.primary.model_id.clone(),
            alias,
            thinking: baseline_binding.primary.default_thinking,
        };

        Ok(Self {
            session_id: config.session_id,
            active: baseline.clone(),
            baseline,
            explicit_model: false,
            explicit_thinking: false,
            active_override_duration: None,
            active_override_lossless_in_place: false,
            tier_bindings,
            enabled_pool: config.enabled_pool,
            cache_guard,
        })
    }

    pub(crate) fn restore_hot_route(
        &mut self,
        baseline: ResolvedModelTarget,
        active: ResolvedModelTarget,
        duration: Option<OverrideDuration>,
        explicit_model: bool,
        explicit_thinking: bool,
    ) {
        self.baseline = baseline;
        self.active = active;
        self.active_override_duration = duration;
        self.active_override_lossless_in_place = false;
        self.explicit_model = explicit_model;
        self.explicit_thinking = explicit_thinking;
    }

    /// 返回会话基准档位与模型 / Return the session's persistent baseline target.
    pub fn baseline(&self) -> &ResolvedModelTarget {
        &self.baseline
    }

    /// 返回当前生效档位与模型（含临时借调）/ Return the currently active target.
    pub fn active(&self) -> &ResolvedModelTarget {
        &self.active
    }

    /// 返回当前生效的临时借调时长（若无借调则为 `None`）/ Return active temporary override duration, if any.
    pub fn active_override_duration(&self) -> Option<OverrideDuration> {
        self.active_override_duration
    }

    /// 返回已启用模型池的全部别名列表 / Return canonical aliases of all enabled pool models.
    pub fn enabled_aliases(&self) -> Vec<String> {
        self.enabled_pool.iter().map(|m| m.alias.clone()).collect()
    }

    /// 返回关联的缓存失效守卫只读引用 / Return a reference to the `CacheInvalidationGuard`.
    pub fn cache_guard(&self) -> &CacheInvalidationGuard {
        &self.cache_guard
    }

    /// 返回关联的缓存失效守卫可变引用 / Return a mutable reference to the `CacheInvalidationGuard`.
    pub fn cache_guard_mut(&mut self) -> &mut CacheInvalidationGuard {
        &mut self.cache_guard
    }

    /// 查询当前「模型 + 通道」的有效 `lossless_thinking_switch`（已计入动态降级）。
    /// Query effective `lossless_thinking_switch` for a model+channel after dynamic downgrades.
    pub fn effective_lossless_thinking_switch(
        &self,
        provider_id: &ProviderId,
        model_id: &str,
        capabilities: &RequestCapabilities,
    ) -> bool {
        self.cache_guard.effective_lossless_thinking_switch(
            provider_id,
            model_id,
            capabilities.lossless_thinking_switch,
        )
    }

    /// 观测单步 `usage.cache_read_tokens` 并在命中暴跌 >50% 时动态降级（返回同步存储事务）。
    /// Observe `cache_read_tokens` and return an optional synchronous store transaction.
    pub fn observe_usage_deferred(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<(CacheDowngradeEvent, Option<PersistDowngradeTask>)> {
        self.cache_guard
            .observe_usage_deferred(provider_id, model_id, cache_read_tokens)
    }

    /// 观测单步 `usage.cache_read_tokens` 并在命中暴跌 >50% 时动态降级（同步写盘版本）。
    /// Observe `cache_read_tokens` for a completed step and trigger downgrade if needed.
    pub fn observe_usage(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<CacheDowngradeEvent> {
        self.cache_guard
            .observe_usage(provider_id, model_id, cache_read_tokens)
    }

    /// 仅在内存清除指定「模型 + 通道」降级状态并返回持久化清理凭据。
    pub fn clear_capability_downgrade_in_memory(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
    ) -> Option<(Arc<dyn CapabilityDowngradeStore>, String, i64)> {
        self.cache_guard
            .clear_channel_in_memory(provider_id, model_id)
    }

    /// 仅在内存清空全部降级状态并返回持久化存储句柄。
    pub fn clear_all_capability_downgrades_in_memory(
        &mut self,
    ) -> Option<Arc<dyn CapabilityDowngradeStore>> {
        self.cache_guard.clear_all_in_memory()
    }

    /// 手动清除指定「模型 + 通道」的能力降级记录 / Manually clear downgrade for a model+channel.
    pub fn clear_capability_downgrade(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
    ) -> std::io::Result<()> {
        self.cache_guard.clear_channel(provider_id, model_id)
    }

    /// 手动清除全部能力降级记录 / Manually clear all persisted capability downgrades.
    pub fn clear_all_capability_downgrades(&mut self) -> std::io::Result<()> {
        self.cache_guard.clear_all()
    }

    /// 通知缓存守卫发生上下文压缩（`Rewind-Squash` / `Skeletal Handoff`），重置基线以防误判。
    /// Notify cache guard that context compaction occurred so smaller prefix is not misclassified.
    pub fn notify_context_compacted(&mut self, provider_id: &ProviderId, model_id: &str) {
        self.cache_guard.on_context_compacted(provider_id, model_id);
    }

    /// 通知缓存守卫整个会话发生上下文压缩 / Reset all model cache baselines after session compaction.
    pub fn notify_all_context_compacted(&mut self) {
        self.cache_guard.on_all_context_compacted();
    }

    /// 仅校验并返回 `ModelSelector` 将解析出的越级结果，不修改路由器状态（用于预检排队越级）。
    /// Preview an override without mutating router state.
    pub fn preview_override(
        &self,
        selector: &ModelSelector,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Result<OverrideOutcome, RejectionError> {
        let target = self.resolve_selector(selector, &self.active)?;
        let previous = self.active.clone();
        let effective_lossless = self.cache_guard.effective_lossless_thinking_switch(
            &target.provider_id,
            &target.model_id,
            capabilities.lossless_thinking_switch,
        );
        let model_changed = target.provider_id != previous.provider_id
            || target.model_id != previous.model_id;
        let thinking_changed = target.thinking != previous.thinking;
        let invalidates_cache = model_changed || (thinking_changed && !effective_lossless);
        let routing_mode = match selector.duration {
            OverrideDuration::Pinned => RoutingMode::InPlace,
            OverrideDuration::Once | OverrideDuration::Turn => {
                if invalidates_cache && estimated_window_tokens > SHADOW_CONSULT_WINDOW_THRESHOLD {
                    RoutingMode::ShadowConsultAndInject
                } else {
                    RoutingMode::InPlace
                }
            }
        };
        let requires_skeletal_handoff = selector.duration == OverrideDuration::Pinned
            && invalidates_cache
            && estimated_window_tokens > PINNED_HANDOFF_WINDOW_THRESHOLD;
        let event = PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: previous.tier,
            active_tier: target.tier,
            active_model: target
                .alias
                .clone()
                .unwrap_or_else(|| target.model_id.clone()),
            active_thinking: target.thinking,
            duration: selector.duration,
            reason: "effort_override".to_string(),
            auto_reverted: false,
        };
        Ok(OverrideOutcome {
            previous,
            active: target,
            duration: selector.duration,
            routing_mode,
            requires_skeletal_handoff,
            replaced_existing_override: self.active_override_duration.is_some(),
            event,
        })
    }

    /// 对应 `session.update` 修改基准档位：仅更新 `baseline`；
    /// 若当前无临时越级/熔断提档，则同步更新 `active`；若正处于 `Turn`/`Once` 越级或熔断提档中，
    /// 则保持 `active` 不被打断，待回合结束时归还至新 `baseline`。
    /// 刷新完整四档位绑定与模型池（对应 tier.set，保留活跃临时越级并在回合结束后归还新基准）。
    /// Refresh all four tier bindings and enabled pool (for tier.set; preserves active temporary override).
    pub fn refresh_bindings(
        &mut self,
        tier_bindings: Vec<TierBindingInfo>,
        enabled_pool: Vec<ModelPoolItem>,
    ) -> Result<(), TierRouterError> {
        let mut new_map = BTreeMap::new();
        for info in tier_bindings {
            new_map.insert(info.tier, info);
        }
        let baseline_binding = new_map
            .get(&self.baseline.tier)
            .ok_or(TierRouterError::MissingBaselineBinding(self.baseline.tier))?;
        let alias = enabled_pool
            .iter()
            .find(|item| {
                item.provider_id == baseline_binding.primary.provider_id
                    && item.model_id == baseline_binding.primary.model_id
            })
            .map(|item| item.alias.clone());
        let mut new_baseline = self.baseline.clone();
        if !self.explicit_model {
            new_baseline.provider_id = baseline_binding.primary.provider_id.clone();
            new_baseline.model_id = baseline_binding.primary.model_id.clone();
            new_baseline.alias = alias;
            if !self.explicit_thinking {
                new_baseline.thinking = baseline_binding.primary.default_thinking;
            }
        }
        self.tier_bindings = new_map;
        self.enabled_pool = enabled_pool;
        self.baseline = new_baseline.clone();
        if self.active_override_duration.is_none() {
            self.active = new_baseline;
            self.cache_guard.clear_pending();
        }
        Ok(())
    }

    pub(crate) fn has_explicit_model(&self) -> bool { self.explicit_model }

    pub(crate) fn has_explicit_thinking(&self) -> bool { self.explicit_thinking }

    fn remember_selection(&mut self, selector: &ModelSelector) {
        if selector.tier.is_some() || selector.explicit_model.is_some() {
            self.explicit_model = selector.explicit_model.is_some();
            self.explicit_thinking = selector.thinking.is_some();
        } else if selector.thinking.is_some() {
            self.explicit_thinking = true;
        }
    }

    pub fn update_baseline(
        &mut self,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RejectionError> {
        let new_baseline = self.resolve_selector(&selector, &self.baseline)?;
        let previous = self.baseline.clone();
        self.remember_selection(&selector);
        self.baseline = new_baseline.clone();

        if self.active_override_duration.is_none() {
            self.active = new_baseline.clone();
            self.cache_guard.clear_pending();
        }

        let event = PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: previous.tier,
            active_tier: new_baseline.tier,
            active_model: new_baseline
                .alias
                .clone()
                .unwrap_or_else(|| new_baseline.model_id.clone()),
            active_thinking: new_baseline.thinking,
            duration: OverrideDuration::Pinned,
            reason: "session_baseline_updated".to_string(),
            auto_reverted: false,
        };

        Ok(OverrideOutcome {
            previous,
            active: self.active.clone(),
            duration: OverrideDuration::Pinned,
            routing_mode: RoutingMode::InPlace,
            requires_skeletal_handoff: false,
            replaced_existing_override: false,
            event,
        })
    }

    /// 校验并应用一次模型/思考越级请求（SPEC 0.6 & 1.8 `UNAVAILABLE_MODEL_OVERRIDE`）。
    /// Validate and apply a `ModelSelector` override (SPEC 0.6 & 1.8 `UNAVAILABLE_MODEL_OVERRIDE`).
    pub fn apply_override(
        &mut self,
        selector: ModelSelector,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Result<OverrideOutcome, RejectionError> {
        self.apply_override_policy(selector,capabilities,estimated_window_tokens,None)
    }
    /// Auto-selection uses the trusted provider/model cache predicate, not stale capability probes.
    pub fn apply_auto_selection(&mut self,selector:ModelSelector,capabilities:&RequestCapabilities,tokens:u64,breaks_cache:bool)->Result<OverrideOutcome,RejectionError> {
        self.apply_override_policy(selector,capabilities,tokens,Some(!breaks_cache))
    }
    fn apply_override_policy(&mut self,selector:ModelSelector,capabilities:&RequestCapabilities,estimated_window_tokens:u64,lossless:Option<bool>)->Result<OverrideOutcome,RejectionError> {
        let target = self.resolve_selector(&selector, &self.active)?;
        let previous = self.active.clone();
        let effective_lossless = lossless.unwrap_or_else(||self.cache_guard.effective_lossless_thinking_switch(
            &target.provider_id,&target.model_id,capabilities.lossless_thinking_switch));
        let model_changed = target.provider_id != previous.provider_id
            || target.model_id != previous.model_id;
        let thinking_changed = target.thinking != previous.thinking;
        let invalidates_cache = model_changed || (thinking_changed && !effective_lossless);

        let routing_mode = match selector.duration {
            OverrideDuration::Pinned => RoutingMode::InPlace,
            OverrideDuration::Once | OverrideDuration::Turn => {
                if invalidates_cache && estimated_window_tokens > SHADOW_CONSULT_WINDOW_THRESHOLD {
                    RoutingMode::ShadowConsultAndInject
                } else {
                    RoutingMode::InPlace
                }
            }
        };

        let requires_skeletal_handoff = selector.duration == OverrideDuration::Pinned
            && invalidates_cache
            && estimated_window_tokens > PINNED_HANDOFF_WINDOW_THRESHOLD;

        // 仅当后端有效支持无损切思考、且相对当前活跃模型发生「同模型、仅改思考强度」的原位切换时挂起监控；
        // 跨模型借调或走影子会诊时不挂起监控（并清除旧挂起以免误判）。
        let same_as_previous_model = !model_changed;
        let thinking_changed_from_prev = thinking_changed;
        let armed_lossless_in_place = routing_mode == RoutingMode::InPlace
            && same_as_previous_model
            && thinking_changed_from_prev
            && effective_lossless;
        if armed_lossless_in_place {
            let is_temporary = selector.duration != OverrideDuration::Pinned;
            self.cache_guard.arm_in_place_thinking_switch_with_kind(
                &target.provider_id,
                &target.model_id,
                effective_lossless,
                is_temporary,
            );
        } else {
            self.cache_guard.clear_pending();
        }

        let replaced_existing_override = match selector.duration {
            OverrideDuration::Pinned => {
                let had_temp = self.active_override_duration.is_some();
                self.remember_selection(&selector);
                self.baseline = target.clone();
                self.active = target.clone();
                self.active_override_duration = None;
                self.active_override_lossless_in_place = false;
                had_temp
            }
            OverrideDuration::Once | OverrideDuration::Turn => {
                let had_temp = self.active_override_duration.is_some();
                self.active = target.clone();
                self.active_override_duration = Some(selector.duration);
                self.active_override_lossless_in_place = armed_lossless_in_place;
                had_temp
            }
        };

        let event = PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: previous.tier,
            active_tier: target.tier,
            active_model: target
                .alias
                .clone()
                .unwrap_or_else(|| target.model_id.clone()),
            active_thinking: target.thinking,
            duration: selector.duration,
            reason: "effort_override".to_string(),
            auto_reverted: false,
        };

        Ok(OverrideOutcome {
            previous,
            active: target,
            duration: selector.duration,
            routing_mode,
            requires_skeletal_handoff,
            replaced_existing_override,
            event,
        })
    }

    /// 单步请求结束时调用：若当前为 `OverrideDuration::Once`，立即弹回基准档位。
    /// Called at step completion: reverts `OverrideDuration::Once` back to baseline.
    pub fn on_step_finished(&mut self) -> RevertOutcome {
        if self.active_override_duration == Some(OverrideDuration::Once) {
            let forward_unconsumed = self
                .cache_guard
                .pending_check()
                .is_some_and(|p| p.is_temporary);
            self.cache_guard.clear_temporary_pending();
            self.revert_to_baseline("once_override_consumed", !forward_unconsumed)
        } else {
            RevertOutcome {
                reverted: false,
                from: self.active.clone(),
                to: self.active.clone(),
                event: None,
            }
        }
    }

    /// 回合结束（正常、报错或取消路径均必须调用）时归还临时借调档位至基准档位。
    /// 仅清理临时越级挂起的 `cache_guard` 核验，保留 `Pinned` 跨回合切思考核验。
    pub fn on_turn_finished(&mut self) -> RevertOutcome {
        let forward_unconsumed = self
            .cache_guard
            .pending_check()
            .is_some_and(|p| p.is_temporary);
        self.cache_guard.clear_temporary_pending();
        match self.active_override_duration {
            Some(OverrideDuration::Turn) | Some(OverrideDuration::Once) => {
                self.revert_to_baseline("turn_idle_revert", !forward_unconsumed)
            }
            Some(OverrideDuration::Pinned) | None => {
                self.active_override_lossless_in_place = false;
                RevertOutcome {
                    reverted: false,
                    from: self.active.clone(),
                    to: self.active.clone(),
                    event: None,
                }
            }
        }
    }

    /// 防降智滑坡熔断触发：当前处于 `Low` 档时仅将 `active_tier` 提档至 `Med`（时长为 `Turn`），
    /// 绝不改写 `baseline`；同时结合窗口大小评估 `InPlace` / `ShadowConsultAndInject` 并清理 `cache_guard` 挂起核验。
    pub fn escalate_from_slump(
        &mut self,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Option<OverrideOutcome> {
        if self.active.tier != Tier::Low {
            return None;
        }

        let previous = self.active.clone();
        let target = if let Some(med_binding) = self.tier_bindings.get(&Tier::Med) {
            let alias = self.find_alias(
                &med_binding.primary.provider_id,
                &med_binding.primary.model_id,
            );
            ResolvedModelTarget {
                tier: Tier::Med,
                provider_id: med_binding.primary.provider_id.clone(),
                model_id: med_binding.primary.model_id.clone(),
                alias,
                thinking: med_binding.primary.default_thinking,
            }
        } else {
            ResolvedModelTarget {
                tier: Tier::Med,
                provider_id: previous.provider_id.clone(),
                model_id: previous.model_id.clone(),
                alias: previous.alias.clone(),
                thinking: previous.thinking,
            }
        };

        let effective_lossless = self.cache_guard.effective_lossless_thinking_switch(
            &target.provider_id,
            &target.model_id,
            capabilities.lossless_thinking_switch,
        );
        let model_changed =
            target.provider_id != previous.provider_id || target.model_id != previous.model_id;
        let thinking_changed = target.thinking != previous.thinking;
        let invalidates_cache = model_changed || (thinking_changed && !effective_lossless);
        let routing_mode =
            if invalidates_cache && estimated_window_tokens > SHADOW_CONSULT_WINDOW_THRESHOLD {
                RoutingMode::ShadowConsultAndInject
            } else {
                RoutingMode::InPlace
            };
        self.cache_guard.clear_pending();

        let had_temp = self.active_override_duration.is_some();
        self.active = target.clone();
        self.active_override_duration = Some(OverrideDuration::Turn);
        self.active_override_lossless_in_place = false;

        let event = PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: previous.tier,
            active_tier: target.tier,
            active_model: target
                .alias
                .clone()
                .unwrap_or_else(|| target.model_id.clone()),
            active_thinking: target.thinking,
            duration: OverrideDuration::Turn,
            reason: "SLUMP_GUARD_ESCALATED".to_string(),
            auto_reverted: false,
        };

        Some(OverrideOutcome {
            previous,
            active: target,
            duration: OverrideDuration::Turn,
            routing_mode,
            requires_skeletal_handoff: false,
            replaced_existing_override: had_temp,
            event,
        })
    }

    fn revert_to_baseline(&mut self, reason: &str, forward_consumed: bool) -> RevertOutcome {
        let reverted_duration = self
            .active_override_duration
            .take()
            .unwrap_or(OverrideDuration::Turn);
        let was_lossless_in_place = std::mem::take(&mut self.active_override_lossless_in_place);
        let from = self.active.clone();
        let to = self.baseline.clone();
        self.active = to.clone();

        // 若 active 已等于 baseline（例如 baseline=Med、临时降 Low 后熔断回 Med），不发出虚假归还事件。
        if from == to {
            return RevertOutcome {
                reverted: false,
                from,
                to,
                event: None,
            };
        }

        // W08: 临时同模型原位切思考完成一次真实请求后弹回 baseline 时，挂起反向切思考缓存核验，
        // 若弹回步的 cache_read 发生 >50% 暴跌，同样触发动态能力降级。
        if was_lossless_in_place
            && forward_consumed
            && from.provider_id == to.provider_id
            && from.model_id == to.model_id
            && from.thinking != to.thinking
            && self.cache_guard.effective_lossless_thinking_switch(
                &to.provider_id,
                &to.model_id,
                true,
            )
        {
            self.cache_guard.arm_in_place_thinking_switch_with_kind(
                &to.provider_id,
                &to.model_id,
                true,
                false,
            );
        }

        let event = PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: from.tier,
            active_tier: to.tier,
            active_model: to.alias.clone().unwrap_or_else(|| to.model_id.clone()),
            active_thinking: to.thinking,
            duration: reverted_duration,
            reason: reason.to_string(),
            auto_reverted: true,
        };

        RevertOutcome {
            reverted: true,
            from,
            to,
            event: Some(event),
        }
    }

    fn resolve_selector(
        &self,
        selector: &ModelSelector,
        base_for_thinking_only: &ResolvedModelTarget,
    ) -> Result<ResolvedModelTarget, RejectionError> {
        if let Some(requested_model) = selector.explicit_model.as_deref() {
            let (pool_item, inferred_variant_thinking) =
                Self::find_enabled_model(&self.enabled_pool, requested_model)
                    .ok_or_else(|| {
                        RejectionError::new(
                            RejectionCode::UnavailableModelOverride,
                            format!("请求的模型 '{requested_model}' 不在已启用/已认证的模型池中"),
                        )
                        .with_detail(json!({
                            "requested_model": requested_model,
                            "available_aliases": self.enabled_aliases(),
                        }))
                    })?;

            let tier = selector
                .tier
                .or_else(|| self.infer_tier(&pool_item.provider_id, &pool_item.model_id))
                .unwrap_or(self.active.tier);
            let thinking = selector
                .thinking
                .or(inferred_variant_thinking)
                .unwrap_or(pool_item.default_thinking);

            return Ok(ResolvedModelTarget {
                tier,
                provider_id: pool_item.provider_id.clone(),
                model_id: pool_item.model_id.clone(),
                alias: Some(pool_item.alias.clone()),
                thinking,
            });
        }

        if let Some(tier) = selector.tier {
            let binding = self.tier_bindings.get(&tier).ok_or_else(|| {
                RejectionError::new(
                    RejectionCode::UnavailableModelOverride,
                    format!("档位 {tier:?} 未配置可用模型绑定"),
                )
                .with_detail(json!({
                    "requested_tier": tier,
                    "available_aliases": self.enabled_aliases(),
                }))
            })?;
            let alias = self.find_alias(&binding.primary.provider_id, &binding.primary.model_id);
            let thinking = selector
                .thinking
                .unwrap_or(binding.primary.default_thinking);
            return Ok(ResolvedModelTarget {
                tier,
                provider_id: binding.primary.provider_id.clone(),
                model_id: binding.primary.model_id.clone(),
                alias,
                thinking,
            });
        }

        // 仅调整 thinking 强度 / Thinking-only adjustment on reference target.
        let mut target = base_for_thinking_only.clone();
        if let Some(thinking) = selector.thinking {
            target.thinking = thinking;
        }
        Ok(target)
    }

    fn find_enabled_model<'a>(
        pool: &'a [ModelPoolItem],
        requested: &str,
    ) -> Option<(&'a ModelPoolItem, Option<ThinkingLevel>)> {
        let find = |name: &str| pool.iter().find(|item| {
            item.alias == name || item.model_id == name
                || format!("{}/{}", item.provider_id.0, item.model_id) == name
        });
        if let Some(item) = find(requested) {
            return Some((item, None));
        }
        let (base, suffix) = requested.rsplit_once('-')?;
        if base.is_empty() {
            return None;
        }
        let thinking = match suffix {
            "off" => ThinkingLevel::Off,
            "low" => ThinkingLevel::Low,
            "medium" => ThinkingLevel::Medium,
            "high" => ThinkingLevel::High,
            "xhigh" => ThinkingLevel::XHigh,
            "max" => ThinkingLevel::Max,
            _ => return None,
        };
        find(base).map(|item| (item, Some(thinking)))
    }

    /// Consult discovery on an explicit miss. Do not rebind tiers or reset any
    /// active/temporary selection or cache state when the catalog changes.
    pub(crate) fn include_discovered_model(
        &mut self,
        requested: &str,
        discover: impl FnOnce() -> Option<Vec<ModelPoolItem>>,
    ) {
        if Self::find_enabled_model(&self.enabled_pool, requested).is_some() {
            return;
        }
        if let Some(pool) = discover() {
            if let Some((item, _)) = Self::find_enabled_model(&pool, requested) {
                self.enabled_pool.push(item.clone());
            }
        }
    }

    fn infer_tier(&self, provider_id: &ProviderId, model_id: &str) -> Option<Tier> {
        for (tier, info) in &self.tier_bindings {
            if info.primary.provider_id == *provider_id && info.primary.model_id == model_id {
                return Some(*tier);
            }
            if let Some(fb) = &info.fallback {
                if fb.provider_id == *provider_id && fb.model_id == model_id {
                    return Some(*tier);
                }
            }
        }
        None
    }

    fn find_alias(&self, provider_id: &ProviderId, model_id: &str) -> Option<String> {
        self.enabled_pool
            .iter()
            .find(|item| item.provider_id == *provider_id && item.model_id == model_id)
            .map(|item| item.alias.clone())
    }
}
