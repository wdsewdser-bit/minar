//! Read-only, opt-in lifetime receipt. No prompt replay or live quota probe.
use super::*;
use crate::runtime_bridge::usage_receipt::diagnostics::price_counts;
use harness_store::metering::EffectiveUsageRoute;
use std::collections::BTreeMap;

const FIELDS: [&str; 10] = [
    "input_uncached",
    "cache_read",
    "cache_write",
    "cache_write_5m",
    "cache_write_1h",
    "cache_write_30m",
    "cache_write_12h",
    "output",
    "reasoning",
    "total_tokens",
];

// Ancestors' aggregates cover child request mirrors; nested team aggregates are
// owned by the lead and are counted on their own stream. A child viewed directly
// instead sees its own request receipts (the parent aggregate is out of scope).
const SQL: &str = "
WITH RECURSIVE tree(id) AS (
    SELECT ?1 UNION SELECT s.id FROM session s JOIN tree t ON s.parent_session_id=t.id
)
SELECT u.source, COALESCE(json_extract(u.native_json,'$.partial')=1,0),
    COALESCE(NULLIF(u.provider_id,''),r.backend_id,'unknown'), COALESCE(NULLIF(u.model_id,''),r.model_id,'unknown'),
    json_extract(u.native_json,'$.effective_route'), json_extract(u.native_json,'$.service_tier'),
    json_extract(u.cost_policy_json,'$.cost_usd'),
    u.input_uncached,u.cache_read,u.cache_write_total,u.cache_write_5m,u.cache_write_1h,
    u.cache_write_30m,u.cache_write_12h,u.output_total,u.reasoning_output_subset,
    CASE WHEN (json_extract(u.native_json,'$.effective_route.billing_profile')='openai_api' OR (u.model_id='claude-haiku-5-5' AND json_extract(u.native_json,'$.effective_route.billing_profile') IN ('anthropic_api','claude_subscription')))
      AND COALESCE(u.input_uncached,0)+COALESCE(u.cache_read,0)+COALESCE(u.cache_write_total,0)>100000
      THEN json_extract(u.native_json,'$.response_samples') END
FROM tree CROSS JOIN run r ON r.session_id=tree.id CROSS JOIN usage u ON u.run_id=r.id
WHERE (COALESCE(json_extract(u.cost_policy_json,'$.billable'),1)<>0 OR r.session_id=?1)
";

#[derive(Default, serde::Serialize)]
struct Count {
    tokens: Option<u64>,
    reported_attempts: u64,
}
#[derive(Default, serde::Serialize)]
struct Coverage {
    total: u64,
    complete: u64,
    partial: u64,
    unknown: u64,
}
#[derive(Default, serde::Serialize)]
struct Cost {
    usd: Option<f64>,
    reported_attempts: u64,
    stored_attempts: u64,
    estimated_attempts: u64,
    inferred_attempts: u64,
    by_basis: BTreeMap<String, u64>,
}

#[derive(serde::Serialize)]
struct Rollup {
    coverage: Coverage,
    totals: BTreeMap<&'static str, Count>,
    cost: Cost,
}
impl Default for Rollup {
    fn default() -> Self {
        Self {
            coverage: Coverage::default(),
            totals: FIELDS.into_iter().map(|k| (k, Count::default())).collect(),
            cost: Cost::default(),
        }
    }
}
impl Rollup {
    fn add(
        &mut self,
        reported: bool,
        partial: bool,
        counts: &[Option<u64>; 9],
        gpt_input_covers_unreported_write: bool,
        cost: Option<&(f64, bool, bool, String)>,
    ) {
        self.coverage.total += 1;
        if !reported {
            self.coverage.unknown += 1;
            return;
        }
        if partial {
            self.coverage.partial += 1;
        } else {
            self.coverage.complete += 1;
        }
        for (name, count) in FIELDS[..9].iter().zip(counts) {
            if let Some(n) = count {
                let item = self.totals.get_mut(name).unwrap();
                item.tokens = Some(item.tokens.unwrap_or_default().saturating_add(*n));
                item.reported_attempts += 1;
            }
        }
        // Reasoning is already included in output. Unknown components never
        // silently become zeros; total is the lower bound and its coverage is
        // the number of receipts with all four fields known.
        let parts = [counts[0], counts[1], counts[2].or(gpt_input_covers_unreported_write.then_some(0)), counts[7]];
        let total = self.totals.get_mut("total_tokens").unwrap();
        if parts.iter().any(Option::is_some) {
            total.tokens =
                Some(parts.iter().flatten().fold(total.tokens.unwrap_or_default(), |a, b| a.saturating_add(*b)));
        }
        if parts.iter().all(Option::is_some) {
            total.reported_attempts += 1;
        }
        if let Some((usd, stored, inferred, basis)) = cost {
            self.cost.usd = Some(self.cost.usd.unwrap_or_default() + usd);
            self.cost.reported_attempts += 1;
            *self.cost.by_basis.entry(basis.clone()).or_default() += 1;
            if *stored {
                self.cost.stored_attempts += 1;
            } else {
                self.cost.estimated_attempts += 1;
                self.cost.inferred_attempts += u64::from(*inferred);
            }
        }
    }
}

fn legacy_route(provider: &str, model: &str) -> Option<EffectiveUsageRoute> {
    use harness_types::UsageBillingProfile as Profile;
    let billing_profile = match provider {
        "chatgpt" => Profile::ChatGptSubscription,
        "claude-bridge" => Profile::ClaudeSubscription,
        "agy" | "gemini" | "google" | "deepseek" | "glm" | "zai" | "zhipu" | "z.ai" | "kimi" | "moonshot"
        | "minimax" => Profile::Unknown,
        _ if harness_providers::usage_prices::openai(model, 0).is_some()
            || harness_providers::usage_prices::claude(model, 0).is_some() =>
        {
            Profile::Unknown
        }
        _ => return None,
    };
    Some(EffectiveUsageRoute {
        provider_id: provider.into(),
        model_id: model.into(),
        kind: provider.into(),
        route: "legacy_builtin_inferred".into(),
        billing_profile,
        quota_bucket_id: None,
    })
}

// A single SDK request can contain many responses. If its aggregate
// crosses an API tier threshold, use individually reconciled samples rather
// than applying the high tier to the entire aggregate.
fn reference_price(
    route: &EffectiveUsageRoute,
    tier: Option<&str>,
    counts: &[Option<u64>; 9],
    observations: Option<&str>,
) -> Option<(f64, String)> {
    use harness_types::UsageBillingProfile as Profile;
    let input = counts[0]?.checked_add(counts[1]?)?.checked_add(counts[2].unwrap_or(0))?;
    let threshold = match route.billing_profile {
        Profile::OpenAiApi => 272_000,
        Profile::AnthropicApi | Profile::ClaudeSubscription if route.model_id == "claude-haiku-5-5" => 100_000,
        _ => return price_counts(route, tier, counts),
    };
    if input <= threshold {
        return price_counts(route, tier, counts);
    }
    let obs = serde_json::from_str::<harness_store::response_observations::Observations>(observations?).ok()?;
    if obs.truncated || obs.samples.is_empty() {
        return None;
    }
    let mut keys = std::collections::HashSet::new();
    let mut sum = [0u64; 4];
    let mut usd = 0.;
    let mut bases = BTreeSet::new();
    for sample in obs.samples {
        if !keys.insert(sample.key) {
            return None;
        }
        let write = sample.write.or_else(|| sample.short?.checked_add(sample.long?))?;
        for (slot, value) in sum.iter_mut().zip([sample.input?, sample.read?, write, sample.output?]) {
            *slot = slot.checked_add(value)?;
        }
        let sample_counts =
            [sample.input, sample.read, Some(write), sample.short, sample.long, None, None, sample.output, None];
        let (cost, basis) = price_counts(route, tier, &sample_counts)?;
        usd += cost;
        bases.insert(basis);
    }
    if sum.map(Some) != [counts[0], counts[1], counts[2], counts[7]] {
        return None;
    }
    Some((usd, format!("reconciled_responses:{}", bases.into_iter().collect::<Vec<_>>().join(","))))
}

pub(super) fn read(c: &rusqlite::Connection, sid: &str) -> std::result::Result<Value, harness_store::StoreError> {
    let mut q = c.prepare_cached(SQL).map_err(harness_store::StoreError::from)?;
    let mut rows = q.query([sid]).map_err(harness_store::StoreError::from)?;
    let mut all = Rollup::default();
    let mut models = BTreeMap::<(String, String), Rollup>::new();
    while let Some(row) = rows.next().map_err(harness_store::StoreError::from)? {
        let get_str = |i| row.get::<_, String>(i).map_err(harness_store::StoreError::from);
        let reported = get_str(0)? == "reported";
        let partial: bool = row.get(1).map_err(harness_store::StoreError::from)?;
        let provider = get_str(2)?;
        let model = get_str(3)?;
        let route: Option<String> = row.get(4).map_err(harness_store::StoreError::from)?;
        let route = route.and_then(|s| serde_json::from_str::<EffectiveUsageRoute>(&s).ok());
        let tier: Option<String> = row.get(5).map_err(harness_store::StoreError::from)?;
        let stored: Option<f64> = row.get(6).map_err(harness_store::StoreError::from)?;
        let observations: Option<String> = row.get(16).map_err(harness_store::StoreError::from)?;
        let mut counts = [None; 9];
        if reported {
            for (i, count) in counts.iter_mut().enumerate() {
                *count = row
                    .get::<_, Option<i64>>(7 + i)
                    .map_err(harness_store::StoreError::from)?
                    .and_then(|v| u64::try_from(v).ok());
            }
        }
        // Built-in subscription IDs identify their profile. Other exact known
        // model IDs only establish a public reference, never gateway billing.
        let inferred_route = if route.is_none() { legacy_route(&provider, &model) } else { None };
        let chosen_route = route.as_ref().or(inferred_route.as_ref());
        let subscription = chosen_route.is_some_and(|r| {
            matches!(
                r.billing_profile,
                harness_types::UsageBillingProfile::ChatGptSubscription
                    | harness_types::UsageBillingProfile::ClaudeSubscription
            )
        });
        let gpt_input_covers_unreported_write = chosen_route.is_some_and(|r| {
            r.billing_profile == harness_types::UsageBillingProfile::ChatGptSubscription
                || (r.billing_profile == harness_types::UsageBillingProfile::Unknown
                    && harness_providers::usage_prices::openai(&r.model_id, 0).is_some())
        });
        // Reprice subscription receipts instead of importing SDK/API-equivalent
        // premiums from legacy keeper policy. Otherwise honor a stored cost,
        // falling back to reference pricing with per-attempt basis.
        let price = stored
            .filter(|v| !subscription && v.is_finite() && *v >= 0.)
            .map(|v| (v, true, false, "stored_reference".to_owned()))
            .or_else(|| {
                chosen_route.and_then(|r| reference_price(r, tier.as_deref(), &counts, observations.as_deref())).map(
                    |(v, basis)| {
                        (
                            v,
                            false,
                            inferred_route.is_some(),
                            if inferred_route.is_some() { format!("inferred:{basis}") } else { basis },
                        )
                    },
                )
            });
        let key = route.as_ref().map(|r| (r.provider_id.clone(), r.model_id.clone())).unwrap_or((provider, model));
        all.add(reported, partial, &counts, gpt_input_covers_unreported_write, price.as_ref());
        models.entry(key).or_default().add(
            reported,
            partial,
            &counts,
            gpt_input_covers_unreported_write,
            price.as_ref(),
        );
    }
    Ok(json!({
        "version":1,"session_id":sid,"scope":"session_and_descendants",
        "coverage":all.coverage,"totals":all.totals,"cost":all.cost,
        "cost_basis":"stored_or_local_api_equivalent_not_invoice",
        "by_model":models.into_iter().map(|((provider_id,model_id),stats)|json!({
            "provider_id":provider_id,"model_id":model_id,"coverage":stats.coverage,"totals":stats.totals,"cost":stats.cost
        })).collect::<Vec<_>>()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::test_support::Fixture;
    use harness_store::metering::RequestMeter;
    use harness_types::TokenUsage;

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifetime_usage_session_get_reads_live_partial_receipt_and_rejects_absent_session() {
        let f = Fixture::new();
        let sid = f.create();
        let params = json!({"session_id":sid,"include":"lifetime_usage"});
        let empty = f.service.session_get(params.clone()).unwrap();
        assert_eq!(empty["lifetime_usage"]["coverage"], json!({"total":0,"complete":0,"partial":0,"unknown":0}));
        assert!(empty["lifetime_usage"]["cost"]["usd"].is_null());
        assert!(empty["lifetime_usage"]["cost"]["by_basis"].as_object().unwrap().is_empty());
        assert!(empty.get("summary").is_none());
        assert!(empty.get("context_usage").is_none());
        assert!(empty["view_revision"].as_str().is_some());

        let req = PreparedRequest {
            session_id: sid.clone().into(),
            run_id: "lifetime-live-run".into(),
            step_id: "live-step".into(),
            provider_id: "asked".into(),
            model_id: "asked-model".into(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: "asked:default".into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 10,
        };
        let mut meter = RequestMeter::new(Some(Arc::new(f.service.store.clone())), &req, 0);
        let unknown = f.service.session_get(params.clone()).unwrap();
        assert_eq!(unknown["lifetime_usage"]["coverage"]["unknown"], 1);
        meter.observe_effective_route(&json!({"provider_id":"chatgpt","model_id":"gpt-6.3-astra",
            "kind":"chatgpt","route":"chatgpt_oauth","billing_profile":"chatgpt_subscription"}));
        meter.usage = Some(TokenUsage {
            input_tokens: 100,
            cache_read_tokens: 200,
            output_tokens: 5,
            reasoning_tokens: Some(2),
            ..Default::default()
        });
        meter.usage_is_partial = true;
        meter.checkpoint();
        let (live, cache_activity) = f.service.session_get_with_cache_activity(params.clone()).unwrap();
        assert!(cache_activity.is_none());
        let receipt = &live["lifetime_usage"];
        assert_eq!(receipt["coverage"], json!({"total":1,"complete":0,"partial":1,"unknown":0}));
        assert_eq!(receipt["totals"]["total_tokens"], json!({"tokens":305,"reported_attempts":1}));
        assert_eq!(receipt["totals"]["cache_write"], json!({"tokens":null,"reported_attempts":0}));
        assert_eq!(receipt["cost"]["reported_attempts"], 1);
        assert_eq!(receipt["cost"]["estimated_attempts"], 1);
        assert_eq!(receipt["cost"]["inferred_attempts"], 0);
        assert!(receipt["cost"]["usd"].as_f64().unwrap() > 0.);
        assert_eq!(receipt["cost"]["by_basis"].as_object().unwrap().len(), 1);
        let model = &receipt["by_model"][0];
        assert_eq!(model["provider_id"], "chatgpt");
        assert_eq!(model["model_id"], "gpt-6.3-astra");
        assert_eq!(model["coverage"], receipt["coverage"]);
        assert_eq!(model["cost"], receipt["cost"]);
        meter.usage_is_partial = false;
        drop(meter);
        let final_receipt = f.service.session_get(params.clone()).unwrap();
        assert_eq!(
            final_receipt["lifetime_usage"]["coverage"],
            json!({"total":1,"complete":1,"partial":0,"unknown":0})
        );
        assert_eq!(final_receipt["lifetime_usage"]["cost"], receipt["cost"]);
        assert_eq!(
            f.service.session_get(json!({"session_id":"not-present","include":"lifetime_usage"})).unwrap_err().code,
            Error::not_found().code
        );
        let deleted = sid.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute("UPDATE session SET state='deleted' WHERE id=?1", [deleted])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(f.service.session_get(params).unwrap_err().code, Error::not_found().code);
    }

    #[test]
    fn gpt_implicit_write_preserves_null_field_and_complete_total() {
        let mut rollup = Rollup::default();
        let counts = [Some(10), Some(20), None, None, None, None, None, Some(5), Some(2)];
        rollup.add(true, false, &counts, true, None);
        assert_eq!(rollup.totals["total_tokens"].tokens, Some(35));
        assert_eq!(rollup.totals["total_tokens"].reported_attempts, 1);
        assert_eq!(rollup.totals["cache_write"].tokens, None);
        assert_eq!(rollup.totals["cache_write"].reported_attempts, 0);
        assert_eq!(rollup.totals["reasoning"].tokens, Some(2));
        let proxy = legacy_route("custom-gpt", "gpt-6.3-astra").unwrap();
        assert_eq!(proxy.billing_profile, harness_types::UsageBillingProfile::Unknown);
        assert!(reference_price(&proxy, None, &counts, None).is_some());
        assert!(legacy_route("custom-gpt", "unrecognized-model").is_none());
    }
    #[test]
    fn lifetime_counts_parent_rows_and_grandchild_aggregates_once() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE session(id TEXT PRIMARY KEY,parent_session_id TEXT);
            CREATE TABLE run(id TEXT PRIMARY KEY,session_id TEXT,backend_id TEXT,model_id TEXT);
            CREATE TABLE usage(run_id TEXT,source TEXT,native_json TEXT,cost_policy_json TEXT,
                provider_id TEXT,model_id TEXT,input_uncached INTEGER,cache_read INTEGER,cache_write_total INTEGER,
                cache_write_5m INTEGER,cache_write_1h INTEGER,cache_write_30m INTEGER,cache_write_12h INTEGER,
                output_total INTEGER,reasoning_output_subset INTEGER);
            INSERT INTO session VALUES('root',NULL),('child','root'),('grandchild','child'),('other',NULL);
            INSERT INTO run VALUES('a','root','p','m'),('b','root','p','m'),('c','child','p','m'),
                ('d','child','p','m'),('e','grandchild','p','m'),('f','other','p','m'),('g','root','p','m');
            INSERT INTO usage VALUES
                ('a','reported','{}','{"cost_usd":0.5}','p','m',10,20,30,30,0,NULL,NULL,5,2),
                ('b','reported','{}','{}','p','m',100,200,0,0,0,NULL,NULL,5,1),
                ('c','reported','{}','{"billable":false}','p','m',100,200,0,0,0,NULL,NULL,5,1),
                ('d','reported','{"partial":true}','{}','p','m',7,8,NULL,NULL,NULL,NULL,NULL,9,NULL),
                ('e','reported','{}','{"billable":false}','p','m',7,8,NULL,NULL,NULL,NULL,NULL,9,NULL),
                ('f','reported','{}','{}','p','m',99,99,99,99,0,NULL,NULL,99,99),
                ('g','estimated','{}','{}','p','m',999,999,999,999,0,NULL,NULL,999,999);
        "#,
        )
        .unwrap();
        let receipt = read(&db, "root").unwrap();
        assert_eq!(receipt["coverage"], json!({"total":4,"complete":2,"partial":1,"unknown":1}));
        assert_eq!(receipt["totals"]["input_uncached"], json!({"tokens":117,"reported_attempts":3}));
        assert_eq!(receipt["totals"]["total_tokens"], json!({"tokens":394,"reported_attempts":2}));
        assert_eq!(receipt["totals"]["cache_write"], json!({"tokens":30,"reported_attempts":2}));
        assert_eq!(receipt["cost"]["usd"], 0.5);
        let child = read(&db, "child").unwrap();
        assert_eq!(child["coverage"]["total"], 2);
        assert_eq!(child["totals"]["input_uncached"]["tokens"], 107);
        // Third-party receipts have unknown billing, but an exact model ID
        // and actual token counts. Show the known reference sum, not zero or
        // an inferred invoice; one missing receipt stays visibly unknown.
        db.execute_batch(
            r#"
            INSERT INTO session VALUES('proxy',NULL);
            INSERT INTO run VALUES('proxy-a','proxy','1','gpt-6.3-astra'),('proxy-b','proxy','1','gpt-6.3-astra');
            INSERT INTO usage VALUES
            ('proxy-a','reported','{"effective_route":{"provider_id":"1","model_id":"gpt-6.3-astra","kind":"responses","route":"api","billing_profile":"unknown"}}','{}','1','gpt-6.3-astra',100,200,NULL,NULL,NULL,NULL,NULL,5,NULL),
            ('proxy-b','unknown','{}','{}','1','gpt-6.3-astra',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
            "#,
        ).unwrap();
        let proxy_receipt = read(&db, "proxy").unwrap();
        assert_eq!(proxy_receipt["coverage"], json!({"total":2,"complete":1,"partial":0,"unknown":1}));
        assert_eq!(proxy_receipt["totals"]["total_tokens"], json!({"tokens":305,"reported_attempts":1}));
        assert_eq!(proxy_receipt["cost"]["reported_attempts"], 1);
        assert!((proxy_receipt["cost"]["usd"].as_f64().unwrap() - 0.00108).abs() < 1e-12);
        assert!(proxy_receipt["cost"]["by_basis"]
            .as_object()
            .unwrap()
            .keys()
            .any(|v| v.contains("official_model_reference_base")));
        let empty = read(&db, "empty").unwrap();
        assert_eq!(empty["totals"]["total_tokens"]["tokens"], Value::Null);
    }
}
