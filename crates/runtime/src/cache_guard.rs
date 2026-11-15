//! 缓存失效守卫：按「模型 + 通道（后端 ID）」动态监控 `lossless_thinking_switch`（SPEC 0.6 & DESIGN 130–142）。
//! Cache invalidation guard: per-(model, backend-channel) runtime monitoring for `lossless_thinking_switch`.
//!
//! 规则：
//! - 仅当后端声明 `lossless_thinking_switch == true`（且尚未被降级）并发生「同模型、仅改思考强度」的
//!   原位切换（路径 A）时，记录切换前最近一轮的 `cache_read` 作为预期值；
//! - 若切换前 `cache_read == 0`（冷启动）则不监控，防止误判；
//! - 切换后下一轮 `usage.cache_read_tokens` 较预期下跌超过 50% 时，将该「模型 + 通道」在会话内持久降级为
//!   `false`，并发出 `server.warning` 瞬时告警（`CACHE_INVALIDATION_GUARD_DOWNGRADED`）；
//! - 未发生切换的回合、跨模型借调以及原本标为 `false` 的后端均不参与降级监控。

use std::collections::{BTreeMap, BTreeSet};

use harness_types::{EphemeralNotification, ProviderId};
use serde::{Deserialize, Serialize};

/// 缓存失效守卫触发动态降级时发出的 `server.warning` 事件码（SPEC 1.5）。
/// Warning code emitted via `EphemeralNotification::ServerWarning` when cache guard downgrades a channel.
pub const CACHE_INVALIDATION_WARNING_CODE: &str = "CACHE_INVALIDATION_GUARD_DOWNGRADED";

/// 动态降级触发的最小下跌比例阈值（超过 50%，即 `actual * 2 < expected`）。
/// Percentage drop threshold (> 50%) that triggers downgrade.
pub const CACHE_DROP_THRESHOLD_PERCENT: u64 = 50;

/// 「模型 + 通道（后端 ID）」唯一键 / Per-model, per-backend-channel key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModelChannelKey {
    pub provider_id: ProviderId,
    pub model_id: String,
}

impl ModelChannelKey {
    /// 构造模型与后端通道复合键 / Construct a `ModelChannelKey`.
    pub fn new(provider_id: ProviderId, model_id: impl Into<String>) -> Self {
        Self {
            provider_id,
            model_id: model_id.into(),
        }
    }
}

/// 待核验的同模型原位切思考记录 / Pending post-switch cache read verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwitchCheck {
    pub key: ModelChannelKey,
    pub expected_cache_read: u64,
}

/// 动态降级告警记录（含 `server.warning` 载荷）/ Structured downgrade alert with `server.warning` notification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheDowngradeEvent {
    pub key: ModelChannelKey,
    pub expected_cache_read: u64,
    pub actual_cache_read: u64,
    pub drop_percent: u64,
    pub notification: EphemeralNotification,
}

/// 运行时 `CacheInvalidationGuard` 状态机 / Runtime `CacheInvalidationGuard` state machine.
#[derive(Clone, Debug, Default)]
pub struct CacheInvalidationGuard {
    downgraded: BTreeSet<ModelChannelKey>,
    last_cache_read: BTreeMap<ModelChannelKey, u64>,
    pending_check: Option<PendingSwitchCheck>,
}

impl CacheInvalidationGuard {
    /// 创建新的缓存失效守卫 / Create a new `CacheInvalidationGuard`.
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回指定「模型 + 通道」的有效 `lossless_thinking_switch` 值。
    /// Return the effective `lossless_thinking_switch` for a `(provider_id, model_id)` pair.
    pub fn effective_lossless_thinking_switch(
        &self,
        provider_id: &ProviderId,
        model_id: &str,
        declared: bool,
    ) -> bool {
        if !declared {
            return false;
        }
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        !self.downgraded.contains(&key)
    }

    /// 判断指定「模型 + 通道」是否已被动态降级 / Return `true` if this model+channel was downgraded.
    pub fn is_downgraded(&self, provider_id: &ProviderId, model_id: &str) -> bool {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.downgraded.contains(&key)
    }

    /// 返回全部已被降级的「模型 + 通道」键列表 / Return all downgraded `(provider_id, model_id)` keys.
    pub fn downgraded_channels(&self) -> Vec<ModelChannelKey> {
        self.downgraded.iter().cloned().collect()
    }

    /// 返回当前挂起的切换后核验状态（如有）/ Return the pending verification check, if any.
    pub fn pending_check(&self) -> Option<&PendingSwitchCheck> {
        self.pending_check.as_ref()
    }

    /// 清除挂起的切换核验（如发生跨模型借调或回合异常/取消结束时）/ Clear any pending switch check.
    pub fn clear_pending(&mut self) {
        self.pending_check = None;
    }

    /// 当发生「同模型、仅改思考强度」的原位切换时调用，按需挂起下一轮 `cache_read` 核验。
    /// Arm post-switch cache-read verification for an in-place same-model thinking switch.
    ///
    /// 若后端未声明 `lossless_thinking_switch`、该通道已降级、或切换前 `cache_read == 0`（冷启动），
    /// 则不挂起监控。
    pub fn arm_in_place_thinking_switch(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        declared_lossless: bool,
    ) {
        if !self.effective_lossless_thinking_switch(provider_id, model_id, declared_lossless) {
            self.pending_check = None;
            return;
        }

        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        let expected_cache_read = self.last_cache_read.get(&key).copied().unwrap_or(0);
        if expected_cache_read == 0 {
            // 冷启动 0 前缀缓存不参与监控，避免误判 / Do not arm on cold-start zero cache_read.
            self.pending_check = None;
            return;
        }

        self.pending_check = Some(PendingSwitchCheck {
            key,
            expected_cache_read,
        });
    }

    /// 观测某一步模型返回的 `cache_read_tokens`，更新最近基线并在命中 >50% 暴跌时降级告警。
    /// Observe `cache_read_tokens` from a step's usage report and downgrade if drop > 50%.
    pub fn observe_usage(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<CacheDowngradeEvent> {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.last_cache_read.insert(key.clone(), cache_read_tokens);

        let pending = self.pending_check.take()?;
        if pending.key != key || pending.expected_cache_read == 0 {
            return None;
        }

        let expected = pending.expected_cache_read;
        // 严格整数判断下跌超过 50%：(expected - actual) / expected > 0.50 <=> actual * 2 < expected
        if (cache_read_tokens as u128) * 2 < (expected as u128) {
            self.downgraded.insert(key.clone());
            let drop_percent =
                (((expected - cache_read_tokens) as u128 * 100) / (expected as u128)) as u64;
            let message = format!(
                "检测到 {}/{} 同模型切换思考后 cache_read 由 {} 跌至 {}（下跌 {}% > {}%），已将 lossless_thinking_switch 动态降级为 false",
                key.provider_id.0,
                key.model_id,
                expected,
                cache_read_tokens,
                drop_percent,
                CACHE_DROP_THRESHOLD_PERCENT
            );
            let notification = EphemeralNotification::ServerWarning {
                code: CACHE_INVALIDATION_WARNING_CODE.to_string(),
                message,
            };
            Some(CacheDowngradeEvent {
                key,
                expected_cache_read: expected,
                actual_cache_read: cache_read_tokens,
                drop_percent,
                notification,
            })
        } else {
            None
        }
    }
}
