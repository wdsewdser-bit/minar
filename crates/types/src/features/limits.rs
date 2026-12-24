//! How large the context may grow, and at which fill level the session moves to a new window.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::HarnessFeatures;

impl HarnessFeatures {
    /// Whether user-configured handoff thresholds are active.
    pub fn has_custom_handoff_thresholds(&self) -> bool {
        self.handoff_soft_remind_percent.is_some() || self.handoff_force_percent.is_some()
    }

    /// Apply user-configured soft-remind and force handoff percentages onto `base` while preserving `0 < hint < urge < force < 1`.
    pub fn apply_handoff_thresholds(&self, base: ContextThresholds) -> ContextThresholds {
        if !self.has_custom_handoff_thresholds() {
            return base;
        }
        let base_urge =
            ((base.urge * 100.0).round() as u8).clamp(MIN_HANDOFF_SOFT_REMIND_PERCENT, MAX_HANDOFF_SOFT_REMIND_PERCENT);
        let base_force =
            ((base.force * 100.0).round() as u8).clamp(MIN_HANDOFF_FORCE_PERCENT, MAX_HANDOFF_FORCE_PERCENT);
        let mut urge_pct = self
            .handoff_soft_remind_percent
            .unwrap_or(base_urge)
            .clamp(MIN_HANDOFF_SOFT_REMIND_PERCENT, MAX_HANDOFF_SOFT_REMIND_PERCENT);
        let mut force_pct = self
            .handoff_force_percent
            .unwrap_or(base_force)
            .clamp(MIN_HANDOFF_FORCE_PERCENT, MAX_HANDOFF_FORCE_PERCENT);
        if urge_pct >= force_pct {
            match (self.handoff_soft_remind_percent, self.handoff_force_percent) {
                (Some(_), None) => {
                    force_pct = urge_pct.saturating_add(10).min(MAX_HANDOFF_FORCE_PERCENT);
                    if urge_pct >= force_pct {
                        urge_pct = force_pct.saturating_sub(1).max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    }
                }
                (None, Some(_)) => {
                    urge_pct = force_pct.saturating_sub(10).max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    if urge_pct >= force_pct {
                        urge_pct = force_pct.saturating_sub(1).max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    }
                }
                _ => {
                    force_pct = urge_pct.saturating_add(1).min(MAX_HANDOFF_FORCE_PERCENT);
                    urge_pct = urge_pct.min(force_pct.saturating_sub(1));
                }
            }
        }
        let urge = (urge_pct as f32) / 100.0;
        let force = (force_pct as f32) / 100.0;
        let hint = base.hint.min((urge - 0.05).max(0.05));
        ContextThresholds { hint, urge, force }
    }
}

/// Allowed range for soft-remind handoff threshold percentage.
pub const MIN_HANDOFF_SOFT_REMIND_PERCENT: u8 = 10;
pub const MAX_HANDOFF_SOFT_REMIND_PERCENT: u8 = 95;
/// Allowed range for force handoff threshold percentage.
pub const MIN_HANDOFF_FORCE_PERCENT: u8 = 15;
pub const MAX_HANDOFF_FORCE_PERCENT: u8 = 99;

/// Reserved token headroom for skeletal handoff execution.
pub const HANDOFF_RESERVE_TOKENS: u64 = 20_000;

/// Relative context handoff thresholds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextThresholds {
    /// Hint threshold (default 0.50).
    pub hint: f32,
    /// Urge threshold (default 0.75).
    pub urge: f32,
    /// Final warning (default 0.90); forcing happens at the limit.
    pub force: f32,
}

impl Default for ContextThresholds {
    fn default() -> Self {
        Self { hint: 0.50, urge: 0.75, force: 0.90 }
    }
}

/// Context limits and handoff ratios.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextLimits {
    /// Configured context ceiling (default 256_000).
    pub limit_tokens: u64,
    /// Three-stage handoff thresholds.
    pub thresholds: ContextThresholds,
    /// Cache-expiry handoff ratio.
    pub cache_expiry_handoff_ratio: f32,
    /// Optional agy-bridge micro-window rebuild ratio (default None).
    pub agy_micro_window_ratio: Option<f32>,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            limit_tokens: 256_000,
            thresholds: ContextThresholds::default(),
            cache_expiry_handoff_ratio: 0.25,
            agy_micro_window_ratio: None,
        }
    }
}

/// Validation error for ContextLimits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("invalid context limits: {reason}")]
pub struct ContextLimitsError {
    pub reason: String,
}

impl ContextLimits {
    /// Validate thresholds (0 < hint < urge < force < 1) and ratios in (0, 1).
    pub fn validate(&self) -> Result<(), ContextLimitsError> {
        if self.limit_tokens == 0 {
            return Err(ContextLimitsError { reason: "limit_tokens must be greater than 0".into() });
        }

        let ContextThresholds { hint, urge, force } = self.thresholds;
        if !(hint.is_finite() && urge.is_finite() && force.is_finite()) {
            return Err(ContextLimitsError { reason: "thresholds must be finite floats".into() });
        }
        if !(0.0 < hint && hint < urge && urge < force && force < 1.0) {
            return Err(ContextLimitsError { reason: "thresholds must satisfy 0 < hint < urge < force < 1".into() });
        }

        let r1 = self.cache_expiry_handoff_ratio;
        if !r1.is_finite() || !(0.0 < r1 && r1 < 1.0) {
            return Err(ContextLimitsError { reason: "cache_expiry_handoff_ratio must be in (0, 1)".into() });
        }

        if let Some(r2) = self.agy_micro_window_ratio {
            if !r2.is_finite() || !(0.0 < r2 && r2 < 1.0) {
                return Err(ContextLimitsError { reason: "agy_micro_window_ratio must be in (0, 1)".into() });
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::features::patch::HarnessFeaturesPatch;
    use crate::features::DEFAULT_IMAGE_TTL_TURNS;

    #[test]
    fn configurable_handoff_thresholds_image_ttl_and_tier2_defaults_and_patches() {
        let base = HarnessFeatures::default();
        assert!(!base.enable_tier2_preflight);
        assert_eq!(base.image_ttl_turns, DEFAULT_IMAGE_TTL_TURNS);
        assert_eq!(base.handoff_soft_remind_percent, None);
        assert_eq!(base.handoff_force_percent, None);

        // Legacy JSON missing all 4 fields deserializes with exact defaults.
        let mut legacy = serde_json::to_value(&base).unwrap();
        for key in ["enable_tier2_preflight", "image_ttl_turns", "handoff_soft_remind_percent", "handoff_force_percent"]
        {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let restored: HarnessFeatures = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored, base);

        // Patching sets explicit values, and explicit null resets optional overrides to None.
        let mut f = base.clone();
        let set_patch: HarnessFeaturesPatch = serde_json::from_value(json!({
            "enable_tier2_preflight": true,
            "image_ttl_turns": 6,
            "handoff_soft_remind_percent": 70,
            "handoff_force_percent": 85
        }))
        .unwrap();
        f.apply_patch(&set_patch);
        assert!(f.enable_tier2_preflight);
        assert_eq!(f.image_ttl_turns, 6);
        assert_eq!(f.handoff_soft_remind_percent, Some(70));
        assert_eq!(f.handoff_force_percent, Some(85));
        let resolved = f.apply_handoff_thresholds(ContextThresholds::default());
        assert_eq!(resolved.urge, 0.70);
        assert_eq!(resolved.force, 0.85);
        assert!(resolved.hint < resolved.urge && resolved.urge < resolved.force);

        // Omitting fields leaves them untouched; explicit null resets to auto default.
        let partial: HarnessFeaturesPatch = serde_json::from_value(json!({
            "handoff_soft_remind_percent": null
        }))
        .unwrap();
        f.apply_patch(&partial);
        assert_eq!(f.handoff_soft_remind_percent, None);
        assert_eq!(f.handoff_force_percent, Some(85));

        // Inverted percentages are safely normalized so 0 < hint < urge < force < 1 always holds.
        let mut inverted = base.clone();
        inverted.handoff_soft_remind_percent = Some(92);
        inverted.handoff_force_percent = Some(80);
        let safe = inverted.apply_handoff_thresholds(ContextThresholds::default());
        assert!(0.0 < safe.hint && safe.hint < safe.urge && safe.urge < safe.force && safe.force < 1.0);
    }
}
