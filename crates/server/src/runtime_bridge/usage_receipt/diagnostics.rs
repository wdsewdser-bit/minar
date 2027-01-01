//! Bounded, allowlisted read model. No external traffic or historical repricing
//! as a real debit. SDK response totals and aggregate usage may legitimately differ.
use harness_providers::usage_prices as prices;
use harness_store::metering::EffectiveUsageRoute;
use harness_store::response_observations::{Observations, Sample};
use harness_types::UsageBillingProfile as Profile;
use serde_json::{json, Value};
use std::collections::HashSet;

const LIMIT: usize = 2048;

/// USD-equivalent reference estimate, not an invoice. TOKEN_FIELDS order:
/// uncached, read, write total, 5m, 1h, 30m, 12h, output, reasoning subset.
pub(in crate::runtime_bridge) fn price_counts(
    route: &EffectiveUsageRoute,
    tier: Option<&str>,
    counts: &[Option<u64>; 9],
) -> Option<(f64, String)> {
    if !matches!(tier, None | Some("standard" | "default" | "auto")) {
        return None;
    }
    let [input, read, write, short, long, w30, w12, output, _] = *counts;
    let (input, read, output) = (input?, read?, output?);
    let model = route.model_id.as_str();
    let write = write.or_else(|| short?.checked_add(long?)).or_else(|| w30?.checked_add(w12?));
    // These public model references are separately labelled and never passed
    // off as the gateway invoice. An exact, observed model ID is enough for
    // a model reference; it does not establish the gateway's tariff.
    if route.billing_profile == Profile::Unknown {
        let provider = route.provider_id.to_ascii_lowercase();
        let model = if provider == "agy" {
            model
                .strip_suffix("-medium")
                .or_else(|| model.strip_suffix("-high"))
                .or_else(|| model.strip_suffix("-low"))
                .unwrap_or(model)
        } else {
            model
        };
        // Exact public model IDs are sufficient for a base-rate comparison
        // even when a third-party gateway does not report its billing profile.
        // Do not infer subscription/API billing, long-context premiums, or a
        // gateway debit from its model name. Report ordinary input once.
        if let Some(p) = prices::openai(model, 0) {
            let amount = (input.checked_add(write.unwrap_or(0))? as f64 * p.input
                + read as f64 * p.cache_read
                + output as f64 * p.output)
                / 1e6;
            return amount.is_finite().then_some((
                amount,
                format!(
                    "v2:official_model_reference_base_no_premiums:{}:{}:{model}",
                    prices::DATE,
                    prices::OPENAI_SOURCE
                ),
            ));
        }
        if let Some(p) = prices::claude(model, 0) {
            let write = write?;
            // Honor known TTLs; otherwise a 5-minute reference is a
            // conservative model-price comparison, not a billed amount.
            let long = long.unwrap_or(0);
            if long > write || short.is_some_and(|a| a > write - long) {
                return None;
            }
            let amount = (input as f64 * p.input
                + read as f64 * p.cache_read
                + (write - long) as f64 * p.cache_write_5m
                + long as f64 * p.cache_write_1h
                + output as f64 * p.output)
                / 1e6;
            return amount.is_finite().then_some((
                amount,
                format!("v2:official_model_reference_base:{}:{}:{model}", prices::DATE, prices::CLAUDE_SOURCE),
            ));
        }
        let ([i, r, o], source) = prices::other_reference(model)?;
        // A legacy row lacking an explicit effective route is eligible only
        // for the built-in family IDs allowed by the caller.
        if route.route == "legacy_builtin_inferred" {
            let matches_family = match source {
                prices::GEMINI_SOURCE => matches!(provider.as_str(), "agy" | "gemini" | "google"),
                prices::DEEPSEEK_SOURCE => provider == "deepseek",
                prices::GLM_SOURCE => matches!(provider.as_str(), "glm" | "zai" | "zhipu" | "z.ai"),
                prices::KIMI_SOURCE => matches!(provider.as_str(), "kimi" | "moonshot"),
                prices::MINIMAX_SOURCE => provider == "minimax",
                _ => false,
            };
            if !matches_family {
                return None;
            }
        }
        // Kimi 5m writes cost the uncached rate. Only K3.1 Pro's 1h
        // write rate ($4/M) is verified in the provider's context-caching guide.
        let kimi_premium = if source == prices::KIMI_SOURCE {
            match write? {
                0 => 0.,
                total => {
                    let (a, b) = (short?, long?);
                    if a.checked_add(b)? != total {
                        return None;
                    }
                    if b > 0 && model != "kimi-k3.1-pro" {
                        return None;
                    }
                    b as f64 * i
                }
            }
        } else {
            0.
        };
        let write = write.unwrap_or(0);
        if source == prices::MINIMAX_SOURCE
            && model == "MiniMax-M3"
            && input.checked_add(read)?.checked_add(write)? > 512_000
        {
            return None;
        }
        let amount = (input.checked_add(write)? as f64 * i + read as f64 * r + output as f64 * o + kimi_premium) / 1e6;
        let label = if source == prices::DEEPSEEK_SOURCE {
            "official_model_reference_peak"
        } else {
            "official_model_reference_only"
        };
        return amount.is_finite().then_some((amount, format!("v2:{label}:{}:{source}:{model}", prices::DATE)));
    }
    let (p, write_cost, label, source) = match route.billing_profile {
        Profile::ChatGptSubscription => {
            // The decoder's uncached count already includes any unreported writes;
            // if writes are reported they are disjoint, and must be added once.
            let p = prices::openai(model, 0).or_else(|| {
                // These older Codex models have an explicit USD enterprise
                // rate card for the same three token classes; not API pricing.
                if !matches!(model, "gpt-5.2" | "gpt-5.3-codex") {
                    return None;
                }
                Some(harness_providers::prefetch_cost::TokenPrices {
                    input: 1.75,
                    output: 14.,
                    cache_read: 0.175,
                    cache_write_5m: 1.75,
                    cache_write_1h: 1.75,
                })
            })?;
            let cost = write.unwrap_or(0) as f64 * p.input;
            (p, cost, "codex_subscription_usd_equivalent", prices::CODEX_SOURCE)
        }
        Profile::OpenAiApi => {
            let write = write?;
            let total = input.checked_add(read)?.checked_add(write)?;
            let p = prices::openai(model, total)?;
            let cost = if write == 0 {
                0.
            } else {
                let (a, b) = (w30?, w12?);
                if a.checked_add(b)? != write {
                    return None;
                }
                a as f64 * p.cache_write_5m + b as f64 * p.cache_write_1h
            };
            (p, cost, "openai_api_standard_reference", prices::OPENAI_SOURCE)
        }
        Profile::AnthropicApi | Profile::ClaudeSubscription => {
            let write = write?;
            let total = input.checked_add(read)?.checked_add(write)?;
            let p = prices::claude(model, total)?;
            if route.billing_profile == Profile::ClaudeSubscription {
                // Subscription-equivalent estimate: both TTLs normalized to 5m.
                let cost = write as f64 * p.cache_write_5m;
                (p, cost, "claude_subscription_usd_equivalent", prices::CLAUDE_SOURCE)
            } else {
                let cost = if write == 0 {
                    0.
                } else {
                    let (a, b) = (short.unwrap_or(0), long.unwrap_or(0));
                    if a.checked_add(b)? != write {
                        return None;
                    }
                    a as f64 * p.cache_write_5m + b as f64 * p.cache_write_1h
                };
                (p, cost, "anthropic_api_standard_reference", prices::CLAUDE_SOURCE)
            }
        }
        _ => return None,
    };
    let total = (input as f64 * p.input + read as f64 * p.cache_read + output as f64 * p.output + write_cost) / 1e6;
    let basis = format!("v2:{label}:{}:{source}:{}", prices::DATE, model);
    total.is_finite().then_some((total, basis))
}

fn price(route: &EffectiveUsageRoute, tier: Option<&str>, sample: &Sample) -> Option<(f64, String)> {
    price_counts(
        route,
        tier,
        &[sample.input, sample.read, sample.write, sample.short, sample.long, None, None, sample.output, None],
    )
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
    pub(super) fn add(&mut self, run: &str, data: &Value, complete: bool, counts: &[Option<u64>; 9]) {
        let Ok(observed) = serde_json::from_value::<Observations>(data["response_samples"].clone()) else {
            return;
        };
        self.truncated |= observed.truncated;
        let route = serde_json::from_value::<EffectiveUsageRoute>(data["effective_route"].clone()).ok();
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
            let id = blake3::hash(format!("{run}\0{provider}\0{}", sample.key).as_bytes()).to_hex()[..32].to_string();
            if !self.seen.insert(id.clone()) {
                full = false;
                continue;
            }
            let summary = sample.summary();
            let elapsed = sample.started_at_ms.filter(|&t| t >= 0 && t <= at).map(|t| at - t);
            let pricing = route.as_ref().and_then(|r| price(r, tier, &sample));
            let writes = sample.write.or_else(|| sample.short?.checked_add(sample.long?));
            for (slot, n) in sum.iter_mut().zip([sample.input, sample.read, writes, sample.output]) {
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

    pub(super) fn finish(mut self, c: &rusqlite::Connection, sid: &str, run: &str) -> rusqlite::Result<Value> {
        self.samples.sort_by_key(|s| s["at_ms"].as_i64());
        let mut q = c.prepare(
            "SELECT at_ms,
            CASE type WHEN 'context.activated' THEN 'window'
                      WHEN 'context.handoff_advised' THEN 'advice'
                      WHEN 'context.handoff_rejected' THEN 'cooldown'
                      WHEN 'diagnostic.hint' THEN 'hint' END
          FROM event WHERE stream_id=?1 AND run_id=?2 AND
            ((type='context.activated' AND json_extract(payload_json,'$.reason')='skeletal_handoff') OR
              type IN ('context.handoff_advised','diagnostic.hint') OR
             (type='context.handoff_rejected' AND json_extract(payload_json,'$.reason')='cooldown'))
          ORDER BY seq LIMIT ?3",
        )?;
        let mut marks = q
            .query_map((sid, run, LIMIT as i64 + 1), |r| {
                Ok(json!({
                    "at_ms":r.get::<_,i64>(0)?,"kind":r.get::<_,String>(1)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let marks_truncated = marks.len() > LIMIT;
        marks.truncate(LIMIT);
        Ok(json!({"version":1,"rows_with_ids":self.rows_with_ids,"balanced_rows":self.balanced_rows,
            "truncated":self.truncated,"samples":self.samples,"marks":marks,"marks_truncated":marks_truncated}))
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
    fn public_reference_is_not_a_gateway_bill() {
        let mut r = route(Profile::Unknown);
        r.provider_id = "deepseek".into();
        r.model_id = "deepseek-flash".into();
        let counts = [Some(1_000_000), Some(1_000_000), None, None, None, None, None, Some(1_000_000), None];
        let (value, basis) = price_counts(&r, None, &counts).unwrap();
        assert!((value - 1.506).abs() < 1e-10);
        assert!(basis.contains("official_model_reference_peak"));
        r.provider_id = "custom_proxy".into();
        let (_, proxy_basis) = price_counts(&r, None, &counts).unwrap();
        assert!(proxy_basis.contains("official_model_reference_peak"));
        r.route = "legacy_builtin_inferred".into();
        assert!(price_counts(&r, None, &counts).is_none());
        r.route = "fixture".into();
        r.provider_id = "kimi".into();
        r.model_id = "kimi-k3.2-flash".into();
        assert!(price_counts(&r, None, &counts).is_none());
    }

    #[test]
    fn unknown_responses_gateway_uses_exact_official_model_base_rate() {
        let mut r = route(Profile::Unknown);
        r.provider_id = "1".into();
        r.kind = "responses".into();
        r.route = "api".into();
        r.model_id = "gpt-6.3-astra".into();
        let counts = [Some(100_000), Some(2_000_000), None, None, None, None, None, Some(50_000), None];
        let (cost, basis) = price_counts(&r, Some("default"), &counts).unwrap();
        assert!((cost - 3.6).abs() < 1e-10);
        assert!(basis.contains("official_model_reference_base_no_premiums"));
        assert!(basis.contains(prices::OPENAI_SOURCE));
        let mut explicit_write = counts;
        explicit_write[2] = Some(100);
        assert!((price_counts(&r, None, &explicit_write).unwrap().0 - cost - 0.0008).abs() < 1e-10);
        assert!(price_counts(&r, Some("fast"), &counts).is_none());
        r.model_id = "gpt-6.3-astra-custom".into();
        assert!(price_counts(&r, None, &counts).is_none());
    }

    #[test]
    fn codex_no_long_or_write_premium() {
        let mut r = route(Profile::ChatGptSubscription);
        r.model_id = "gpt-6.3-astra".into();
        let counts =
            [Some(300_000), Some(10_000), Some(100_000), None, None, Some(100_000), Some(0), Some(1000), Some(100)];
        let sub = price_counts(&r, None, &counts).unwrap().0;
        assert!((sub - 3.244).abs() < 1e-10);
        let implicit = [Some(400_000), Some(10_000), None, None, None, None, None, Some(1000), Some(100)];
        assert!((price_counts(&r, None, &implicit).unwrap().0 - sub).abs() < 1e-10);
        assert!(price_counts(&r, Some("fast"), &implicit).is_none());
        r.billing_profile = Profile::OpenAiApi;
        let api = price_counts(&r, None, &counts).unwrap().0;
        assert!((api - 6.868).abs() < 1e-10);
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
        assert_eq!(price(&sub, None, &s).unwrap().0, 2.5);
        s.long = s.write;
        assert_eq!(price(&api, None, &s).unwrap().0, 4.);
        assert_eq!(price(&sub, None, &s).unwrap().0, 2.5);
        let (reference, basis) = price(&route(Profile::Unknown), None, &s).unwrap();
        assert_eq!(reference, 4.);
        assert!(basis.contains("official_model_reference_base"));
        assert!(price(&api, Some("priority"), &s).is_none());
        s.read = None;
        assert!(price(&sub, None, &s).is_none());
    }
}
