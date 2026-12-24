//! The meter of one model request: a row in the usage table and the `usage.recorded` events about it.

use std::cell::Cell;
use std::sync::Arc;

use harness_types::clock::now_ms;
use harness_types::{PreparedRequest, QuotaBucketId, TokenUsage, UsageBillingProfile};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::blobs::is_bare_blake3_hex;
use crate::event_log::{append_in_tx, NewEvent};
use crate::metering::{project_event_in_tx, record_usage_in_tx, upsert_usage_in_tx};
use crate::response_observations::Observations;
use crate::{CachedSql, Store, StoreError};

fn opaque_account_ref(value: Option<&str>) -> Option<String> {
    value.filter(|v| is_bare_blake3_hex(v)).map(str::to_owned)
}

fn request_purpose(store: Option<&Store>, session: &str) -> &'static str {
    if session.contains("-subagent-")
        && store.is_some_and(|store| {
            store
                .read_with(|db| {
                    Ok(db
                        .query_row("SELECT parent_session_id FROM session WHERE id=?1", [session], |row| {
                            row.get::<_, Option<String>>(0)
                        })
                        .optional()?)
                })
                .ok()
                .flatten()
                .flatten()
                .is_some()
        })
    {
        "subagent"
    } else {
        "main"
    }
}

/// Where a request really went, as the host saw it when the request left. It is never guessed from a provider name in the
/// history or from the current connection settings: without a route there is no evidence for a bill.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EffectiveUsageRoute {
    pub provider_id: String,
    pub model_id: String,
    pub kind: String,
    pub route: String,
    pub billing_profile: UsageBillingProfile,
    #[serde(default)]
    pub quota_bucket_id: Option<String>,
}

/// `request` without its prompt. A meter needs only the ids, writes them often and outlives the
/// step, while the prompt can be megabytes.
fn identity_of(request: &PreparedRequest) -> PreparedRequest {
    PreparedRequest {
        session_id: request.session_id.clone(),
        run_id: request.run_id.clone(),
        step_id: request.step_id.clone(),
        provider_id: request.provider_id.clone(),
        model_id: request.model_id.clone(),
        tier: request.tier,
        thinking: request.thinking,
        quota_bucket_id: request.quota_bucket_id.clone(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: Value::Null,
        max_output_tokens: request.max_output_tokens,
    }
}

/// Who answered a request, and what that used.
struct Answer {
    provider: String,
    model: String,
    bucket: String,
    route: Option<EffectiveUsageRoute>,
    usage: Option<TokenUsage>,
}

/// Meters one request. Its row exists before the request is sent, and `Drop` writes the last counters, also when the
/// stream fails or its future is dropped.
pub struct RequestMeter {
    dispatch_ms: i64,
    responses: Observations,
    shadow_started_at: Option<i64>,
    write_failed: Cell<bool>,
    store: Option<Arc<Store>>,
    request: PreparedRequest,
    /// Child request rows are evidence; the parent aggregate remains the billable row.
    purpose: &'static str,
    pub usage: Option<TokenUsage>,
    pub usage_is_partial: bool,
    pub actual_model: Option<String>,
    effective_route: Option<EffectiveUsageRoute>,
    effective_account_ref: Option<String>,
    pub service_tier: Option<String>,
    pub requested_service_tier: Option<String>,
}

impl RequestMeter {
    pub fn new(store: Option<Arc<Store>>, request: &PreparedRequest, epoch: u64) -> Self {
        let purpose = request_purpose(store.as_deref(), request.session_id.as_str());
        let meter = Self {
            dispatch_ms: now_ms(),
            responses: Default::default(),
            shadow_started_at: None,
            write_failed: false.into(),
            store,
            request: identity_of(request),
            purpose,
            usage: None,
            usage_is_partial: false,
            actual_model: None,
            effective_route: None,
            effective_account_ref: None,
            service_tier: None,
            requested_service_tier: None,
        };
        if let Some(store) = &meter.store {
            let req = meter.request.clone();
            if let Err(e) = store.write_with(move |tx, _| {
                let p = json!({"tier":req.tier,"backend":req.provider_id,"model":req.model_id,"thinking":req.thinking});
                project_event_in_tx(
                    tx,
                    req.session_id.as_str(),
                    "run.started",
                    Some(req.run_id.as_str()),
                    &p,
                    now_ms(),
                )?;
                tx.execute_cached(
                    "UPDATE run SET epoch_no=?2 WHERE id=?1",
                    params![req.run_id.as_str(), epoch as i64],
                )?;
                record_usage_in_tx(
                    tx,
                    req.run_id.as_str(),
                    req.step_id.as_str(),
                    purpose,
                    req.provider_id.as_str(),
                    &req.model_id,
                    req.quota_bucket_id.as_str(),
                    None,
                    now_ms(),
                )
            }) {
                meter.write_failed.set(true);
                eprintln!("metering request start failed for {}: {e}", request.run_id.as_str());
            }
        }
        meter
    }

    /// Auxiliary usage uses the existing prefetch bucket without publishing main usage events.
    pub fn shadow_consult(store: Option<Arc<Store>>, request: &PreparedRequest) -> Self {
        let mut meter = Self::attach_existing(store, identity_of(request), None, false, None);
        meter.shadow_started_at = Some(now_ms());
        meter
    }

    /// Durably replace the request snapshot and publish the same cumulative counters.
    pub fn checkpoint(&self) {
        if let Err(e) = self.persist(true) {
            self.write_failed.set(true);
            eprintln!("metering request checkpoint failed for {}: {e}", self.request.run_id.as_str());
        }
    }

    /// Identity for a replacement meter. The native SDK still owns the prompt; the
    /// actor must never submit this request or copy the prompt into its handoff.
    pub fn handoff_identity(&self) -> PreparedRequest {
        identity_of(&self.request)
    }

    /// Rebind an existing metered request without recording another request start.
    pub fn attach_existing(
        store: Option<Arc<Store>>,
        request: PreparedRequest,
        usage: Option<TokenUsage>,
        usage_is_partial: bool,
        actual_model: Option<String>,
    ) -> Self {
        // The retiring meter checkpointed this exact row before handing off.
        // Use the stored provenance so an older manifest also remains readable.
        let saved = store
            .as_ref()
            .and_then(|store| {
                store
                    .read_with(|c| {
                        Ok(c.query_row(
                            "SELECT native_json FROM usage WHERE run_id=?1 AND request_key=?2",
                            (request.run_id.as_str(), request.step_id.as_str()),
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?)
                    })
                    .ok()
                    .flatten()
            })
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or_default();
        let purpose = request_purpose(store.as_deref(), request.session_id.as_str());
        Self {
            dispatch_ms: saved["dispatch_ms"].as_i64().unwrap_or_else(now_ms),
            responses: serde_json::from_value(saved["response_samples"].clone()).unwrap_or_default(),
            shadow_started_at: None,
            write_failed: false.into(),
            store,
            request,
            purpose,
            usage,
            usage_is_partial,
            actual_model,
            effective_route: serde_json::from_value(saved["effective_route"].clone()).ok(),
            effective_account_ref: opaque_account_ref(saved["effective_account_ref"].as_str()),
            service_tier: saved["service_tier"].as_str().map(str::to_owned),
            requested_service_tier: saved["requested_service_tier"].as_str().map(str::to_owned),
        }
    }

    pub fn observe_response<'a>(&mut self, marker: &Value, tools: impl Iterator<Item = (&'a str, &'a str)>) {
        self.responses.observe(marker, tools, self.dispatch_ms, now_ms());
    }

    /// Called on the host-produced request_backend event, before any usage.
    pub fn observe_effective_route(&mut self, identity: &Value) {
        let Some(provider) = identity["provider_id"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(model) =
            identity["effective_model_id"].as_str().or_else(|| identity["model_id"].as_str()).filter(|s| !s.is_empty())
        else {
            return;
        };
        let Some(kind) = identity["kind"].as_str() else {
            return;
        };
        self.effective_route = Some(EffectiveUsageRoute {
            provider_id: provider.into(),
            model_id: model.into(),
            kind: kind.into(),
            route: identity["route"].as_str().unwrap_or("unknown").into(),
            billing_profile: serde_json::from_value(identity["billing_profile"].clone()).unwrap_or_default(),
            quota_bucket_id: identity["quota_bucket_id"].as_str().map(str::to_owned),
        });
        if kind != "chatgpt" {
            self.effective_account_ref = None;
        }
    }

    pub fn effective_provider(&self) -> &str {
        self.effective_route.as_ref().map_or(self.request.provider_id.as_str(), |route| &route.provider_id)
    }

    /// The account marker is local-only and bound to the successful adapter, not the current active menu selection.
    pub fn observe_effective_account(&mut self, account_ref: Option<&str>) {
        if self.effective_route.as_ref().is_some_and(|route| route.kind == "chatgpt") {
            self.effective_account_ref = opaque_account_ref(account_ref);
        }
    }

    /// Fence acknowledgment requires success. While parked, dropping this meter must not write.
    pub fn pause_at_fence(&mut self) -> Result<(), StoreError> {
        if self.write_failed.get() {
            return Err(StoreError::InvalidArgument("request metering has an uncommitted write".into()));
        }
        self.persist(false)?;
        self.store.take();
        Ok(())
    }

    pub fn resume_after_fence(&mut self, store: Option<Arc<Store>>) {
        self.store = store;
    }

    fn persist(&self, publish: bool) -> Result<(), StoreError> {
        let Some(store) = &self.store else { return Ok(()) };
        match self.shadow_started_at {
            Some(started_at) => self.persist_consult(store, started_at),
            None => self.persist_request(store, publish),
        }
    }

    /// The model that answered, as far as the provider told.
    fn answering_model(&self) -> String {
        let routed = self.effective_route.as_ref().map(|route| &route.model_id);
        self.actual_model.as_ref().or(routed).unwrap_or(&self.request.model_id).clone()
    }

    /// A consult is not a step of the run it advises, so its usage gets a private run.
    fn persist_consult(&self, store: &Store, started_at: i64) -> Result<(), StoreError> {
        let req = self.request.clone();
        let usage = self.usage.clone();
        let model = self.answering_model();
        let native_json = json!({
            "usage": usage,
            "provider": req.provider_id.as_str(),
            "model": &model,
            "purpose": "prefetch",
            "shadow_consult": true,
            "consult_model": &model,
            "partial": self.usage_is_partial,
        })
        .to_string();
        store.write_with(move |tx, _| {
            let at = now_ms();
            let sid = req.session_id.as_str();
            let key = req.step_id.as_str();
            let private_run = format!("{sid}:{key}");
            tx.execute_cached(
                "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
                 SELECT ?1,id,epoch_no,?2,?3,?4,?5,'uncertain','{}','{}',?6,?7 FROM session WHERE id=?8
                 ON CONFLICT(id) DO UPDATE SET ended_at_ms=excluded.ended_at_ms",
                params![
                    private_run,
                    json!(req.tier).as_str(),
                    req.provider_id.as_str(),
                    model,
                    json!(req.thinking).as_str(),
                    started_at,
                    at,
                    sid
                ],
            )?;
            upsert_usage_in_tx(
                tx,
                &private_run,
                key,
                "prefetch",
                req.provider_id.as_str(),
                &model,
                req.quota_bucket_id.as_str(),
                usage.as_ref(),
                at,
                &native_json,
                false,
            )
        })
    }

    fn persist_request(&self, store: &Store, publish: bool) -> Result<(), StoreError> {
        let answer = self.answer();
        let native_json = self.native_record(&answer, publish).to_string();
        let event = answer.usage.as_ref().filter(|_| publish).map(|usage| self.usage_event(&answer, usage));
        let (req, purpose) = (self.request.clone(), self.purpose);
        store.write_with(move |tx, _| {
            let at = now_ms();
            upsert_usage_in_tx(
                tx,
                req.run_id.as_str(),
                req.step_id.as_str(),
                purpose,
                &answer.provider,
                &answer.model,
                &answer.bucket,
                answer.usage.as_ref(),
                at,
                &native_json,
                purpose == "subagent",
            )?;
            let Some(payload) = event else { return Ok(()) };
            let event_id: String =
                tx.query_row_cached("SELECT 'evt_' || lower(hex(randomblob(16)))", [], |row| row.get(0))?;
            append_in_tx(
                tx,
                &NewEvent {
                    event_id: &event_id,
                    stream_id: req.session_id.as_str(),
                    kind: "usage.recorded",
                    at_ms: at,
                    operation_id: None,
                    run_id: Some(req.run_id.as_str()),
                    payload: &payload,
                },
            )?;
            Ok(())
        })
    }

    fn answer(&self) -> Answer {
        let requested_bucket = &self.request.quota_bucket_id;
        let provider = self.effective_provider().to_owned();
        let model = self.answering_model();
        let mut route = self.effective_route.clone();
        if let Some(route) = &mut route {
            route.model_id = model.clone();
        }
        let routed_bucket = route.as_ref().and_then(|route| route.quota_bucket_id.clone());
        let bucket = routed_bucket.unwrap_or_else(|| requested_bucket.as_str().to_owned());
        let mut usage = self.usage.clone();
        // An adapter can echo the bucket that was asked for although another provider answered. A bucket that really
        // differs says more, so it stays.
        if provider != self.request.provider_id.as_str() {
            if let Some(echoed) =
                usage.as_mut().filter(|usage| usage.quota_bucket_id.as_ref() == Some(requested_bucket))
            {
                echoed.quota_bucket_id = Some(QuotaBucketId::new(bucket.clone()));
            }
        }
        Answer { provider, model, bucket, route, usage }
    }

    fn requested_route(&self) -> Value {
        json!({"provider_id": self.request.provider_id, "model_id": self.request.model_id})
    }

    /// What the usage row keeps besides the counters.
    fn native_record(&self, answer: &Answer, publish: bool) -> Value {
        let mut record = json!({
            "usage": &answer.usage,
            "provider": &answer.provider,
            "model": &answer.model,
            "purpose": self.purpose,
            "requested_route": self.requested_route(),
            "effective_route": &answer.route,
            "effective_account_ref": &self.effective_account_ref,
        });
        // The samples grow with every response of the request, so they are only written at its end or at a handoff to
        // a new process.
        if !publish && !self.responses.samples.is_empty() {
            record["dispatch_ms"] = json!(self.dispatch_ms);
            record["response_samples"] = json!(&self.responses);
        }
        if self.usage_is_partial {
            record["partial"] = json!(true);
        }
        if self.service_tier.is_some() || self.requested_service_tier.is_some() {
            record["service_tier"] = json!(&self.service_tier);
            record["requested_service_tier"] = json!(&self.requested_service_tier);
        }
        record
    }

    fn usage_event(&self, answer: &Answer, usage: &TokenUsage) -> Value {
        let run = self.request.run_id.as_str();
        let key = self.request.step_id.as_str();
        let quota = usage.quota_bucket_id.as_ref().map_or(answer.bucket.as_str(), |bucket| bucket.as_str());
        json!({
            "usage_id": format!("usage:{run}:{key}"),
            "run_id": run,
            "provider_id": &answer.provider,
            "service_tier": &self.service_tier,
            "requested_service_tier": &self.requested_service_tier,
            "requested_route": self.requested_route(),
            "effective_route": &answer.route,
            "request_key": key,
            "quota_bucket_id": quota,
            "source": "reported",
            "normalized": {
                "quota_bucket_id": quota,
                "source": "reported",
                "in": usage.input_tokens,
                "out": usage.output_tokens,
                "cache_read": usage.cache_read_tokens,
                "cache_write": usage.cache_write_known.then_some(usage.cache_write_tokens),
                "cache_write_known": usage.cache_write_known,
                "cache_write_5m": usage.cache_write_5m_tokens,
                "cache_write_1h": usage.cache_write_1h_tokens,
                "cache_write_30m": usage.cache_write_30m_tokens,
                "cache_write_12h": usage.cache_write_12h_tokens,
                "reasoning_tokens": usage.reasoning_tokens,
                // Every event replaces the prior snapshot with this request key.
                "cumulative": true,
                "partial": self.usage_is_partial,
            },
        })
    }
}

impl Drop for RequestMeter {
    fn drop(&mut self) {
        if let Err(err) = self.persist(false) {
            eprintln!("metering request finalization failed for {}: {err}", self.request.run_id.as_str());
        }
    }
}
