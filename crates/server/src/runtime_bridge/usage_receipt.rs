//! Local-only per-run metering receipt. An API token report is not an invoice;
//! a subscription route is not evidence of either a debit or a free request.
use super::*;
use harness_store::metering::EffectiveUsageRoute;
use std::collections::BTreeMap;

mod diagnostics;

const DISPLAY_LIMIT: usize = 100;

// Tally these columns independently: neither an unknown write nor an unknown
// count becomes a zero. Reasoning is a subset of output, never an additional sum.
const TOKEN_FIELDS: [&str; 9] = [
    "input_uncached",
    "cache_read",
    "cache_write",
    "cache_write_5m",
    "cache_write_1h",
    "cache_write_30m",
    "cache_write_12h",
    "output",
    "reasoning",
];

#[derive(Default, serde::Serialize)]
struct Total {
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

struct Receipt {
    totals: BTreeMap<&'static str, Total>,
    attempts: Vec<Value>,
    coverage: Coverage,
}

impl Receipt {
    fn new() -> Self {
        Self {
            totals: TOKEN_FIELDS
                .into_iter()
                .map(|key| (key, Total::default()))
                .collect(),
            attempts: Vec::new(),
            coverage: Coverage::default(),
        }
    }

    fn add_attempt(
        &mut self,
        request_key: String,
        reported: bool,
        partial: bool,
        tokens_by_field: [Option<u64>; TOKEN_FIELDS.len()],
        detail: Option<(i64, &Value)>,
    ) {
        self.coverage.total += 1;
        let status = if !reported {
            self.coverage.unknown += 1;
            "unknown"
        } else if partial {
            self.coverage.partial += 1;
            "partial"
        } else {
            self.coverage.complete += 1;
            "complete"
        };
        let mut tokens = BTreeMap::<&str, Option<u64>>::new();
        for (key, count) in TOKEN_FIELDS.into_iter().zip(tokens_by_field) {
            if let Some(count) = count {
                let t = self.totals.get_mut(key).expect("known receipt token field");
                t.tokens = Some(t.tokens.unwrap_or_default().saturating_add(count));
                t.reported_attempts += 1;
            }
            if detail.is_some() {
                tokens.insert(key, count);
            }
        }
        if let Some((at, data)) = detail {
            // Project only these fields. Do not return native_json, account refs,
            // policy blobs, prompt text, headers or even unknown provenance fields.
            let requested = &data["requested_route"];
            let requested_route = requested["provider_id"].as_str().zip(requested["model_id"].as_str())
                .map(|(provider_id, model_id)| json!({"provider_id":provider_id, "model_id":model_id}));
            let effective_route =
                serde_json::from_value::<EffectiveUsageRoute>(data["effective_route"].clone())
                    .ok()
                    .map(|v| {
                        json!({"provider_id":v.provider_id,"model_id":v.model_id,"kind":v.kind,
                    "route":v.route,"billing_profile":v.billing_profile})
                    });
            self.attempts.push(json!({
                "request_key":request_key, "observed_at_ms":at, "status":status,
                "requested_route":requested_route, "effective_route":effective_route,
                "tokens":tokens,
                "service_tier":public_tier(&data["service_tier"]),
                "requested_service_tier":public_tier(&data["requested_service_tier"]),
            }));
        }
    }
}

fn public_tier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        matches!(
            *s,
            "auto"
                | "default"
                | "standard"
                | "priority"
                | "fast"
                | "ultrafast"
                | "flex"
                | "batch"
                | "scale"
        )
    })
}

impl RuntimeService {
    /// Read an existing run owned by the supplied session. Unlike usage.get,
    /// this does not poll quota endpoints, route a request, or fetch a price.
    pub fn usage_receipt(&self, params: Value) -> Result<Value> {
        let sid = params["session_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .ok_or_else(Error::invalid)?;
        let run = params["run_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .ok_or_else(Error::invalid)?;
        self.store.read_with(|c| {
            // Pin state, usage and markers to one snapshot while the writer
            // commits new partial/final counters. Exclude mirrored
            // child/prefetch/keeper accounting instead of guessing lineage.
            let tx = c.unchecked_transaction()?;
            let mut q = tx.prepare(
                "SELECT r.state,r.started_at_ms,r.ended_at_ms,u.request_key,u.source,
                        COALESCE(json_extract(u.native_json,'$.partial')=1,0),u.finalized_at_ms,u.native_json,
                        u.input_uncached,u.cache_read,u.cache_write_total,u.cache_write_5m,u.cache_write_1h,
                        u.cache_write_30m,u.cache_write_12h,u.output_total,u.reasoning_output_subset
                 FROM run r JOIN session s ON s.id=r.session_id
                 LEFT JOIN usage u ON u.run_id=r.id AND +u.purpose='main'
                 WHERE s.id=?1 AND r.id=?2 AND s.state<>'deleted'
                 ORDER BY u.finalized_at_ms DESC,u.id DESC",
            )?;
            let mut rows = q.query((sid, run))?;
            let first = rows.next()?.ok_or_else(|| harness_store::StoreError::NotFound { entity: "run", id: run.into() })?;
            let (state, started_at_ms, ended_at_ms): (String, i64, Option<i64>) = (first.get(0)?,first.get(1)?,first.get(2)?);
            let mut receipt = Receipt::new();
            let mut health = diagnostics::Diagnostics::default();
            let mut next = Some(first);
            while let Some(row) = next {
                if let Some(key) = row.get::<_, Option<String>>(3)? {
                    let reported = row.get::<_, String>(4)? == "reported";
                    let partial = row.get::<_, bool>(5)?;
                    let raw: String = row.get(7)?;
                    let data = serde_json::from_str::<Value>(&raw).unwrap_or_default();
                    let detail = if receipt.attempts.len() < DISPLAY_LIMIT {
                        Some((row.get(6)?, &data))
                    } else { None };
                    let mut counts = [None; TOKEN_FIELDS.len()];
                    if reported {
                        for (i, count) in counts.iter_mut().enumerate() {
                            *count = row.get::<_, Option<i64>>(8 + i)?.and_then(|v| u64::try_from(v).ok());
                        }
                    }
                    health.add(run,&data,reported && !partial,&counts);
                    receipt.add_attempt(key, reported, partial, counts, detail);
                }
                next = rows.next()?;
            }
            Ok(json!({
                "version":1, "session_id":sid, "run_id":run, "state":state,
                "started_at_ms":started_at_ms, "ended_at_ms":ended_at_ms,
                "scope":"main_requests_only", "excluded_purposes":["subagent","prefetch","cache_keepalive"],
                "coverage":receipt.coverage, "totals":receipt.totals,
                "diagnostics":health.finish(&tx,sid,run)?,
                "attempts_truncated":receipt.coverage.total > DISPLAY_LIMIT as u64,
                "attempts":receipt.attempts,
                // Provider route and credits are independent of actual cash.
                // Do not transpose direct-API TTLs or long-context rates onto
                // paid-plan/relay transports, or treat a missing bill as $0.
                "charges": {
                    "basis":"not_reconciled", "billed_usd":null, "estimated_usd":null, "subscription_units":null,
                },
            }))
        }).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;
    use harness_store::metering::RequestMeter;
    use harness_types::TokenUsage;

    fn request(sid: &str, key: &str) -> PreparedRequest {
        PreparedRequest {
            session_id: sid.into(),
            run_id: "receipt-fixture".into(),
            step_id: key.into(),
            provider_id: "asked".into(),
            model_id: "asked-model".into(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: "asked:default".into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 10,
        }
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receipt_deduplicates_sdk_frames_preserves_fence_and_never_echoes_native_ids() {
        let f = Fixture::new();
        let sid = f.create();
        let store = Some(Arc::new(f.service.store.clone()));
        let req = request(&sid, "one-sdk-step");
        let mut meter = RequestMeter::new(store.clone(), &req, 0);
        meter.observe_effective_route(&json!({"provider_id":"claude-bridge","model_id":"claude-sonnet-5-5",
            "kind":"claude-bridge","route":"sdk","billing_profile":"claude_subscription"}));
        let marker = json!({"id_hash":"a".repeat(64),"phase":"assistant","tools":[
            {"id_hash":"c".repeat(64),"name":"read_file","input":"never-export"}],
            "counters":{"input":100,"output":2,"read":10,"write":0}});
        meter.observe_response(&marker, std::iter::empty());
        meter.pause_at_fence().unwrap();
        drop(meter);
        let mut resumed = RequestMeter::attach_existing(store, req, None, false, None);
        resumed.observe_response(&marker, std::iter::empty());
        resumed.observe_response(&json!({"id_hash":"b".repeat(64),"phase":"assistant","tools":[],
            "counters":{"input":200,"output":5,"read":20,"write":0}}), std::iter::empty());
        resumed.usage = Some(TokenUsage{input_tokens:300,output_tokens:7,cache_read_tokens:30,cache_write_known:true,..Default::default()});
        resumed.checkpoint();
        drop(resumed);
        let receipt = f.service.usage_receipt(json!({"session_id":sid,"run_id":"receipt-fixture"})).unwrap();
        assert_eq!(receipt["coverage"]["total"],1);
        let d = &receipt["diagnostics"];
        assert_eq!(d["rows_with_ids"],1);
        assert_eq!(d["balanced_rows"],1);
        assert_eq!(d["samples"].as_array().unwrap().len(),2);
        assert_eq!(d["samples"][0]["class"],"read");
        assert_eq!(d["samples"][0]["batch"],1);
        assert!(d["samples"][0]["duration_ms"].is_null());
        assert!(d["samples"][0]["estimated_usd"].is_number());
        assert_eq!(d["samples"][1]["class"],"no_tool");
        assert!(receipt["charges"]["billed_usd"].is_null());
        assert!(!receipt.to_string().contains("never-export"));
        assert!(!receipt.to_string().contains(&"a".repeat(64)));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receipt_separates_partial_unknown_absent_and_observed_zero() {
        let f = Fixture::new();
        let sid = f.create();
        let meter = |key| {
            RequestMeter::new(
                Some(Arc::new(f.service.store.clone())),
                &request(&sid, key),
                0,
            )
        };
        drop(meter("unknown"));
        let mut partial = meter("partial");
        partial
            .observe_effective_route(&json!({"provider_id":"chatgpt","model_id":"gpt-6.3-astra",
            "kind":"chatgpt","route":"chatgpt_oauth","billing_profile":"chatgpt_subscription"}));
        let secret = "f".repeat(64);
        partial.observe_effective_account(Some(&secret));
        partial.usage = Some(TokenUsage {
            input_tokens: 300_000,
            ..Default::default()
        });
        partial.usage_is_partial = true;
        drop(partial);
        let mut complete = meter("complete");
        complete
            .observe_effective_route(&json!({"provider_id":"official","model_id":"gpt-6.3-astra",
            "kind":"responses","route":"api","billing_profile":"openai_api"}));
        complete.service_tier = Some("default".into());
        complete.requested_service_tier = Some("priority".into());
        complete.usage = Some(TokenUsage {
            cache_write_known: true,
            cache_write_30m_tokens: Some(0),
            cache_write_12h_tokens: Some(0),
            output_tokens: 2,
            reasoning_tokens: Some(1),
            ..Default::default()
        });
        drop(complete);
        f.service
            .store
            .write_with(|tx, _| {
                harness_store::metering::record_usage_in_tx(
                    tx,
                    "receipt-fixture",
                    "not-main",
                    "prefetch",
                    "fixture",
                    "ignored",
                    "unknown",
                    None,
                    0,
                )
            })
            .unwrap();
        let response = f
            .service
            .usage_receipt(json!({"session_id":sid,"run_id":"receipt-fixture"}))
            .unwrap();
        assert_eq!(
            response["coverage"],
            json!({"total":3,"complete":1,"partial":1,"unknown":1})
        );
        assert_eq!(
            response["totals"]["input_uncached"],
            json!({"tokens":300000,"reported_attempts":2})
        );
        assert_eq!(
            response["totals"]["cache_write"],
            json!({"tokens":0,"reported_attempts":1})
        );
        assert_eq!(
            response["totals"]["cache_write_1h"],
            json!({"tokens":null,"reported_attempts":0})
        );
        assert_eq!(
            response["totals"]["cache_write_30m"],
            json!({"tokens":0,"reported_attempts":1})
        );
        assert_eq!(
            response["totals"]["reasoning"],
            json!({"tokens":1,"reported_attempts":1})
        );
        assert_eq!(response["totals"]["output"]["tokens"], 2);
        assert_eq!(
            response["charges"],
            json!({"basis":"not_reconciled","billed_usd":null,"estimated_usd":null,"subscription_units":null})
        );
        assert_eq!(response["state"], "running");
        assert!(!response.to_string().contains(&secret));
        let attempts = response["attempts"].as_array().unwrap();
        let status = |value| attempts.iter().find(|a| a["status"] == value).unwrap();
        assert_eq!(
            status("partial")["effective_route"]["billing_profile"],
            "chatgpt_subscription"
        );
        assert_eq!(
            status("complete")["effective_route"]["billing_profile"],
            "openai_api"
        );
        assert!(status("unknown")["effective_route"].is_null());
        assert!(status("unknown")["tokens"]["input_uncached"].is_null());
        assert_eq!(status("complete")["service_tier"], "default");
        assert_eq!(status("complete")["requested_service_tier"], "priority");
        assert!(f
            .service
            .usage_receipt(json!({"session_id":"another-session","run_id":"receipt-fixture"}))
            .is_err());
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receipt_bounds_attempt_detail_without_truncating_totals() {
        let f = Fixture::new();
        let sid = f.create();
        drop(RequestMeter::new(
            Some(Arc::new(f.service.store.clone())),
            &request(&sid, "unreported"),
            0,
        ));
        f.service
            .store
            .write_with(|tx, _| {
                for i in 0..101 {
                    harness_store::metering::record_usage_in_tx(
                        tx,
                        "receipt-fixture",
                        &format!("row-{i}"),
                        "main",
                        "fixture",
                        "legacy",
                        "unknown",
                        Some(&TokenUsage {
                            output_tokens: 1,
                            ..Default::default()
                        }),
                        i,
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let response = f
            .service
            .usage_receipt(json!({"session_id":sid,"run_id":"receipt-fixture"}))
            .unwrap();
        assert_eq!(response["attempts_truncated"], true);
        assert_eq!(
            response["attempts"].as_array().unwrap().len(),
            DISPLAY_LIMIT
        );
        assert_eq!(
            response["coverage"],
            json!({"total":102,"complete":101,"partial":0,"unknown":1})
        );
        assert_eq!(
            response["totals"]["output"],
            json!({"tokens":101,"reported_attempts":101})
        );
        // Never retrofit a price or definitive route onto legacy rows.
        assert!(response["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["effective_route"].is_null()));
    }
}
