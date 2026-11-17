//! Explicit USD / million-token assumptions, not billing data. Unknown models fail closed.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenPrices {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}
impl TokenPrices {
    pub fn valid(&self) -> bool {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write_5m,
            self.cache_write_1h,
        ]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    }
    fn investigation(&self) -> f64 {
        (6500.0 * self.cache_write_1h + 1000.0 * self.output) / 1e6
    }
}
pub fn default_prices() -> BTreeMap<String, TokenPrices> {
    // Override per provider/model for negotiated rates. No fuzzy name matching.
    [
        ("claude-bridge/claude-haiku-5-5", 1.0, 5.0),
        ("claude-bridge/claude-opus-5-5", 15.0, 75.0),
    ]
    .into_iter()
    .map(|(k, i, o)| {
        (
            k.into(),
            TokenPrices {
                input: i,
                output: o,
                cache_read: i * 0.1,
                cache_write_5m: i * 1.25,
                cache_write_1h: i * 2.0,
            },
        )
    })
    .collect()
}
#[derive(Debug, Serialize)]
pub struct NetEstimate {
    pub allowed: bool,
    pub reason: &'static str,
    pub expected_saved_usd: Option<f64>,
    pub child_usd: Option<f64>,
    pub injection_usd: Option<f64>,
    pub net_usd: Option<f64>,
}
pub fn estimate(
    prices: &BTreeMap<String, TokenPrices>,
    main: &str,
    child: &str,
    probability: f64,
) -> NetEstimate {
    let unknown = || NetEstimate {
        allowed: false,
        reason: "unknown_price",
        expected_saved_usd: None,
        child_usd: None,
        injection_usd: None,
        net_usd: None,
    };
    let (Some(m), Some(c)) = (prices.get(main), prices.get(child)) else {
        return unknown();
    };
    if !m.valid() || !c.valid() || !probability.is_finite() {
        return unknown();
    }
    let saved = probability.clamp(0.0, 1.0) * m.investigation();
    let child_cost = c.investigation();
    let injection = 1000.0 * m.cache_write_1h / 1e6;
    let net = saved - child_cost - injection;
    let dearer = m.input > c.input && m.output > c.output;
    NetEstimate {
        allowed: dearer && net > 0.0,
        reason: if !dearer {
            "main_not_dearer"
        } else if net <= 0.0 {
            "non_positive_net"
        } else {
            "positive_net"
        },
        expected_saved_usd: Some(saved),
        child_usd: Some(child_cost),
        injection_usd: Some(injection),
        net_usd: Some(net),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn net_cost_not_latency_controls_dispatch() {
        let p = default_prices();
        let h = "claude-bridge/claude-haiku-5-5";
        let o = "claude-bridge/claude-opus-5-5";
        assert!(!estimate(&p, h, h, 1.0).allowed);
        assert!(!estimate(&p, h, o, 1.0).allowed);
        assert!(estimate(&p, o, h, 0.7).allowed);
        assert!(!estimate(&p, o, h, 0.01).allowed);
        assert_eq!(estimate(&p, "unknown", h, 1.0).reason, "unknown_price");
    }
    #[test]
    fn invalid_rates_rejected() {
        let mut p = default_prices().into_values().next().unwrap();
        p.input = f64::NAN;
        assert!(!p.valid());
        p.input = -1.0;
        assert!(!p.valid());
    }
}
