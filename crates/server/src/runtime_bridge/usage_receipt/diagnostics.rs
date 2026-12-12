//! Bounded, allowlisted read model. No external traffic or historical repricing
//! as a real debit. SDK response totals and aggregate usage may legitimately differ.
use harness_providers::prefetch_cost::{default_prices, TokenPrices};
use harness_store::metering::EffectiveUsageRoute;
use harness_store::response_observations::{Observations, Sample};
use harness_types::UsageBillingProfile as Profile;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

static PRICES: LazyLock<BTreeMap<String, TokenPrices>> = LazyLock::new(default_prices);
const LIMIT: usize = 2048;

fn price(
    route: &EffectiveUsageRoute,
    tier: Option<&str>,
    sample: &Sample,
) -> Option<(f64, String)> {
    // These are *local normalization assumptions*, not official billing data.
    // No API long-context or TTL multiplier is inferred for subscriptions.
    if !matches!(tier, None | Some("standard" | "default" | "auto")) {
        return None;
    }
    let p = PRICES.get(&format!("{}/{}", route.provider_id, route.model_id))?;
    let write = sample
        .write
        .or_else(|| sample.short?.checked_add(sample.long?))?;
    let write_cost = match route.billing_profile {
        Profile::ClaudeSubscription => write as f64 * p.cache_write_5m,
        Profile::AnthropicApi if write == 0 => 0.,
        Profile::AnthropicApi => {
            let (short, long) = (sample.short.unwrap_or(0), sample.long.unwrap_or(0));
            if short.checked_add(long)? != write {
                return None;
            }
            short as f64 * p.cache_write_5m + long as f64 * p.cache_write_1h
        }
        _ => return None,
    };
    let total = (sample.input? as f64 * p.input
        + sample.read? as f64 * p.cache_read
        + sample.output? as f64 * p.output
        + write_cost)
        / 1e6;
    let long = if route.billing_profile == Profile::ClaudeSubscription {
        p.cache_write_5m
    } else {
        p.cache_write_1h
    };
    let basis = format!(
        "v1:{:?}:{}:{}:{}:{}:{}",
        route.billing_profile, p.input, p.cache_read, p.cache_write_5m, long, p.output
    );
    total.is_finite().then_some((total, basis))
}

#[derive(Default)]
pub(super) struct Diagnostics {
    rows_with_ids: usize,
    balanced_rows: usize,
    truncated: bool,
    seen: HashSet<String>,
    samples: Vec<Value>,
}

impl Diagnostics {
    pub(super) fn add(
        &mut self,
        run: &str,
        data: &Value,
        complete: bool,
        counts: &[Option<u64>; 9],
    ) {
        let Ok(observed) = serde_json::from_value::<Observations>(data["response_samples"].clone())
        else {
            return;
        };
        self.truncated |= observed.truncated;
        let route =
            serde_json::from_value::<EffectiveUsageRoute>(data["effective_route"].clone()).ok();
        let tier = data["service_tier"].as_str();
        let mut sum = [Some(0u64); 4];
        let before = self.samples.len();
        let mut full = complete && !observed.truncated;
        for sample in observed.samples {
            let Some(at) = sample.observed_at_ms else {
                full = false;
                continue;
            };
            if self.samples.len() >= LIMIT {
                self.truncated = true;
                full = false;
                break;
            }
            if sample.key.len() != 64 || !sample.key.bytes().all(|b| b.is_ascii_hexdigit()) {
                full = false;
                continue;
            }
            let provider = route.as_ref().map(|r| r.provider_id.as_str()).unwrap_or("");
            let id = blake3::hash(format!("{run}\0{provider}\0{}", sample.key).as_bytes()).to_hex()
                [..32]
                .to_string();
            if !self.seen.insert(id.clone()) {
                full = false;
                continue;
            }
            let summary = sample.summary();
            let elapsed = sample
                .started_at_ms
                .filter(|&t| t >= 0 && t <= at)
                .map(|t| at - t);
            let pricing = route.as_ref().and_then(|r| price(r, tier, &sample));
            let writes = sample
                .write
                .or_else(|| sample.short?.checked_add(sample.long?));
            for (slot, n) in sum
                .iter_mut()
                .zip([sample.input, sample.read, writes, sample.output])
            {
                *slot = slot.and_then(|v| v.checked_add(n?));
            }
            self.samples.push(json!({
                "key":id,"at_ms":at,"duration_ms":elapsed,
                "timing":if sample.direct {"dispatch"} else {"stream"},
                "class":summary.map(|(kind,_)|kind),"batch":summary.map(|(_,width)|width),
                "input":sample.input,"read":sample.read,"write":writes,"output":sample.output,
                "estimated_usd":pricing.as_ref().map(|(usd,_)|usd),"basis":pricing.map(|(_,basis)|basis),
            }));
        }
        if self.samples.len() > before {
            self.rows_with_ids += 1;
            // If neither side reports cache writes (e.g. subscription), we
            // can reconcile the other counters without inventing known zeros.
            if full
                && sum[0].is_some()
                && sum[1].is_some()
                && sum[3].is_some()
                && sum == [counts[0], counts[1], counts[2], counts[7]]
            {
                self.balanced_rows += 1;
            }
        }
    }

    pub(super) fn finish(
        mut self,
        c: &rusqlite::Connection,
        sid: &str,
        run: &str,
    ) -> rusqlite::Result<Value> {
        self.samples.sort_by_key(|s| s["at_ms"].as_i64());
        let mut q=c.prepare("SELECT at_ms,
            CASE type WHEN 'context.activated' THEN 'window'
                      WHEN 'context.handoff_advised' THEN 'advice'
                      WHEN 'context.handoff_rejected' THEN 'cooldown'
                      WHEN 'diagnostic.hint' THEN 'hint' END
          FROM event WHERE stream_id=?1 AND run_id=?2 AND
            ((type='context.activated' AND json_extract(payload_json,'$.reason')='skeletal_handoff') OR
              type IN ('context.handoff_advised','diagnostic.hint') OR
             (type='context.handoff_rejected' AND json_extract(payload_json,'$.reason')='cooldown'))
          ORDER BY seq LIMIT ?3")?;
        let mut marks = q
            .query_map((sid, run, LIMIT as i64 + 1), |r| {
                Ok(json!({
                    "at_ms":r.get::<_,i64>(0)?,"kind":r.get::<_,String>(1)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let marks_truncated = marks.len() > LIMIT;
        marks.truncate(LIMIT);
        Ok(
            json!({"version":1,"rows_with_ids":self.rows_with_ids,"balanced_rows":self.balanced_rows,
            "truncated":self.truncated,"samples":self.samples,"marks":marks,"marks_truncated":marks_truncated}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(profile: Profile) -> EffectiveUsageRoute {
        EffectiveUsageRoute {
            provider_id: "claude-bridge".into(),
            model_id: "claude-sonnet-5-5".into(),
            kind: "claude-bridge".into(),
            route: "fixture".into(),
            billing_profile: profile,
            quota_bucket_id: None,
        }
    }

    #[test]
    fn subscription_and_api_normalization_are_not_interchangeable() {
        let mut s = Sample::default();
        s.input = Some(0);
        s.read = Some(0);
        s.output = Some(0);
        s.write = Some(1_000_000);
        let api = route(Profile::AnthropicApi);
        let sub = route(Profile::ClaudeSubscription);
        assert!(price(&api, None, &s).is_none());
        assert_eq!(price(&sub, None, &s).unwrap().0, 3.75);
        s.long = s.write;
        assert_eq!(price(&api, None, &s).unwrap().0, 6.);
        assert_eq!(price(&sub, None, &s).unwrap().0, 3.75);
        assert!(price(&route(Profile::Unknown), None, &s).is_none());
        assert!(price(&api, Some("priority"), &s).is_none());
        s.read = None;
        assert!(price(&sub, None, &s).is_none());
    }
}
