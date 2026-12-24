//! Cost ledger helpers. Call inside the owning write transaction; errors must propagate.
use crate::{CachedSql, Store, StoreError};
use harness_types::{PreparedRequest, TokenUsage, UsageBillingProfile};
use rusqlite::OptionalExtension;
use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

fn opaque_account_ref(value: Option<&str>) -> Option<String> {
    value.filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_owned)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|e| {
            eprintln!("metering clock is before Unix epoch: {e}");
            std::time::Duration::ZERO
        })
        .as_millis() as i64
}

/// Request identity is stable across updates/replay; no tool.state/prefetch mirrors are billed.
pub fn record_usage_in_tx(
    tx: &Transaction<'_>,
    run: &str,
    key: &str,
    purpose: &str,
    provider: &str,
    model: &str,
    quota: &str,
    usage: Option<&TokenUsage>,
    at: i64,
) -> Result<(), StoreError> {
    let native_json = json!({"usage":usage,"provider":provider,"model":model,"purpose":purpose}).to_string();
    upsert_usage_in_tx(tx, run, key, purpose, provider, model, quota, usage, at, &native_json, false)
}

fn upsert_usage_in_tx(
    tx: &Transaction<'_>,
    run: &str,
    key: &str,
    purpose: &str,
    provider: &str,
    model: &str,
    quota: &str,
    usage: Option<&TokenUsage>,
    at: i64,
    native_json: &str,
    mark_subagent_non_billable: bool,
) -> Result<(), StoreError> {
    let integer = |n: u64| n.min(i64::MAX as u64) as i64;
    let initial_cost_policy = if mark_subagent_non_billable {
        r#"{"billable":false,"covered_by":"parent_subagent_aggregate"}"#
    } else {
        "{}"
    };
    tx.execute_cached(
        "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_write_5m,cache_write_1h,cache_read,output_total,reasoning_output_subset,native_json,cost_policy_json,finalized_at_ms,purpose,provider_id,model_id,cache_write_total,cache_write_30m,cache_write_12h)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
         ON CONFLICT(run_id,request_key) DO UPDATE SET
           source=excluded.source,
           input_uncached=excluded.input_uncached,
           cache_write_5m=excluded.cache_write_5m,
           cache_write_1h=excluded.cache_write_1h,
           cache_write_30m=excluded.cache_write_30m,
           cache_write_12h=excluded.cache_write_12h,
           cache_read=excluded.cache_read,
           output_total=excluded.output_total,
           reasoning_output_subset=excluded.reasoning_output_subset,
           native_json=excluded.native_json,
           cost_policy_json=CASE
             WHEN ?21 THEN json_set(usage.cost_policy_json,'$.billable',json('false'),'$.covered_by','parent_subagent_aggregate')
             ELSE usage.cost_policy_json
           END,
           finalized_at_ms=excluded.finalized_at_ms,
           provider_id=CASE WHEN excluded.purpose='main' THEN excluded.provider_id ELSE usage.provider_id END,
           model_id=excluded.model_id,
           cache_write_total=excluded.cache_write_total,
           quota_bucket_id=excluded.quota_bucket_id",
        params![
            format!("usage:{run}:{key}"),
            run,
            key,
            usage
                .and_then(|u| u.quota_bucket_id.as_ref())
                .map(|q| q.as_str())
                .unwrap_or(quota),
            if usage.is_some() { "reported" } else { "unknown" },
            usage.map(|u| integer(u.input_tokens)),
            usage.and_then(|u| u.cache_write_5m_tokens).map(integer),
            usage.and_then(|u| u.cache_write_1h_tokens).map(integer),
            usage.map(|u| integer(u.cache_read_tokens)),
            usage.map(|u| integer(u.output_tokens)),
            usage.and_then(|u| u.reasoning_tokens).map(integer),
            native_json,
            initial_cost_policy,
            at,
            purpose,
            provider,
            model,
            usage
                .filter(|u| u.cache_write_known)
                .map(|u| integer(u.cache_write_tokens)),
            usage
                .filter(|u| u.cache_write_known)
                .and_then(|u| u.cache_write_30m_tokens)
                .map(integer),
            usage
                .filter(|u| u.cache_write_known)
                .and_then(|u| u.cache_write_12h_tokens)
                .map(integer),
            mark_subagent_non_billable,
        ],
    )?;
    Ok(())
}

/// Project lifecycle events atomically with their durable event (also accepts legacy minimal payloads).
pub fn project_event_in_tx(
    tx: &Transaction<'_>,
    sid: &str,
    kind: &str,
    run: Option<&str>,
    p: &Value,
    at: i64,
) -> Result<(), StoreError> {
    if kind == "run.started" {
        let Some(rid) = run.or_else(|| p["run_id"].as_str()) else {
            eprintln!("metering legacy run.started for {sid} has no run id; cannot attribute usage");
            return Ok(());
        };
        tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
            SELECT ?1,id,epoch_no,COALESCE(?3,active_tier),COALESCE(?4,backend_id),COALESCE(?5,model_id),COALESCE(?6,'off'),'running',?7,?8,?9 FROM session WHERE id=?2
            ON CONFLICT(id) DO NOTHING",
            params![rid,sid,p["tier"].as_str(),p["backend"].as_str(),p["model"].as_str(),p["thinking"].as_str(),p["budget_ref"].to_string(),p["authorization_ref"].to_string(),at])?;
        tx.execute_cached(
            "UPDATE job SET parent_run_id=?1 WHERE session_id=?2 AND kind='subagent' AND parent_run_id IS NULL
            AND json_extract(spec_json,'$.origin_run_id')=?1",
            (rid, sid),
        )?;
    } else if kind == "run.finished" {
        if let Some(rid) = run.or_else(|| p["run_id"].as_str()) {
            tx.execute_cached(
                "UPDATE run SET state=?2,ended_at_ms=?3 WHERE id=?1",
                params![rid, p["status"].as_str().unwrap_or("uncertain"), at],
            )?;
            // A failed/cancelled turn before provider launch still has an explicit unknown row.
            let identity: Option<(String, String)> = {
                let mut q=tx.prepare_cached("SELECT backend_id,model_id FROM run WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM usage WHERE run_id=?1) AND NOT EXISTS(SELECT 1 FROM session WHERE id=run.session_id AND parent_session_id IS NOT NULL)")?;
                let mut rows = q.query([rid])?;
                rows.next()?.map(|r| Ok::<_, rusqlite::Error>((r.get(0)?, r.get(1)?))).transpose()?
            };
            if let Some((provider, model)) = identity {
                record_usage_in_tx(tx, rid, "unstarted", "main", &provider, &model, "unknown", None, at)?;
            }
        }
    } else if kind == "cache.keepalive" {
        let key =
            p["request_key"].as_str().ok_or_else(|| StoreError::InvalidArgument("keepalive missing key".into()))?;
        let rid = format!("{sid}:keepalive:{key}");
        let provider = p["provider"].as_str().unwrap_or("unknown");
        let model = p["model"].as_str().unwrap_or("unknown");
        let usage =
            if p["usage"].is_null() { None } else { Some(serde_json::from_value::<TokenUsage>(p["usage"].clone())?) };
        tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms) SELECT ?1,id,epoch_no,active_tier,?3,?4,?8,?5,'{}','{}',?6,?7 FROM session WHERE id=?2 ON CONFLICT(id) DO NOTHING",params![rid,sid,provider,model,p["status"].as_str().unwrap_or("failed"),at-p["duration_ms"].as_i64().unwrap_or(0),at,p["thinking"].as_str().unwrap_or("off")])?;
        record_usage_in_tx(tx, &rid, key, "cache_keepalive", provider, model, "unknown", usage.as_ref(), at)?;
        tx.execute_cached(
            "UPDATE usage SET native_json=?3,cost_policy_json=?4 WHERE run_id=?1 AND request_key=?2",
            params![rid, key, p.to_string(), json!({"cost_usd":p["cost_usd"],"basis":p["cost_basis"]}).to_string()],
        )?;
    } else if matches!(kind, "subagent.completed" | "subagent.failed") {
        project_subagent_usage_in_tx(
            tx,
            sid,
            p,
            at,
            Some(if kind == "subagent.completed" { "succeeded" } else { "failed" }),
        )?;
    }
    Ok(())
}

/// A private child has one aggregate ledger row on its parent's stream. Live
/// snapshots and the terminal event must use the same key, including on restart.
pub fn project_subagent_usage_in_tx(
    tx: &Transaction<'_>,
    sid: &str,
    p: &Value,
    at: i64,
    terminal_state: Option<&str>,
) -> Result<(), StoreError> {
    let call = p["call_id"].as_str().ok_or_else(|| StoreError::InvalidArgument("subagent missing call_id".into()))?;
    let key = p["usage_request_key"].as_str().unwrap_or(call);
    let rid = format!("{sid}:subagent:{key}");
    let purpose = if p["trigger"] == "prefetch" { "prefetch" } else { "subagent" };
    let provider = p["provider"].as_str().unwrap_or("unknown");
    let model = p["actual_model"].as_str().or_else(|| p["model"].as_str()).unwrap_or("unknown");
    let usage =
        if p["usage"].is_null() { None } else { Some(serde_json::from_value::<TokenUsage>(p["usage"].clone())?) };
    // This aggregate is not an active parent turn. Until settlement (or a
    // restart with no job to settle) its outcome is unknown.
    let changed = tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
        SELECT ?1,id,epoch_no,COALESCE(?3,'low'),?4,?5,'off',COALESCE(?6,'uncertain'),'{}','{}',?7,?8 FROM session WHERE id=?2
        ON CONFLICT(id) DO UPDATE SET state=excluded.state,ended_at_ms=excluded.ended_at_ms,
        model_id=CASE WHEN ?5='unknown' THEN run.model_id ELSE excluded.model_id END WHERE run.ended_at_ms IS NULL",
        params![rid,sid,p["tier"].as_str(),provider,model,terminal_state,at.saturating_sub(p["duration_ms"].as_i64().unwrap_or(0)),terminal_state.map(|_| at)])?;
    if terminal_state.is_none() && changed == 0 {
        return Ok(()); // Never reopen a settled dispatch with a late live sample.
    }
    // Crash recovery has no fresh counters; retain the last reported snapshot.
    if usage.is_none()
        && tx.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM usage WHERE run_id=?1 AND request_key=?2 AND source='reported')",
            params![rid, key],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(());
    }
    record_usage_in_tx(tx, &rid, key, purpose, provider, model, "subagent", usage.as_ref(), at)?;
    if terminal_state.is_none() || p["usage_partial"] == true {
        tx.execute_cached("UPDATE usage SET native_json=json_set(native_json,'$.partial',json('true')) WHERE run_id=?1 AND request_key=?2", params![rid,key])?;
    }
    Ok(())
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

/// Owns the request snapshot even if the stream errors, is cancelled, or its future is dropped.
/// Effective route metadata is captured at dispatch, not inferred from a historical
/// provider name or current connection settings. An absent route is not billable evidence.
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

/// An unknown row is inserted before launch; Drop finalizes the latest observed counters.
pub struct RequestMeter {
    dispatch_ms: i64,
    responses: crate::response_observations::Observations,
    shadow_started_at: Option<i64>,
    write_failed: std::cell::Cell<bool>,
    store: Option<std::sync::Arc<Store>>,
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
    pub fn new(store: Option<std::sync::Arc<Store>>, request: &PreparedRequest, epoch: u64) -> Self {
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
    pub fn shadow_consult(store: Option<std::sync::Arc<Store>>, request: &PreparedRequest) -> Self {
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
        store: Option<std::sync::Arc<Store>>,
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

    pub fn resume_after_fence(&mut self, store: Option<std::sync::Arc<Store>>) {
        self.store = store;
    }

    fn persist(&self, publish: bool) -> Result<(), StoreError> {
        if let Some(store) = &self.store {
            let shadow_started_at = self.shadow_started_at;
            // Linear in the number of distinct responses, once at settlement
            // or a hot-handoff fence. No per-frame writes or new usage rows.
            let response_facts =
                (!publish && !self.responses.samples.is_empty()).then(|| (self.dispatch_ms, json!(&self.responses)));
            let req = self.request.clone();
            let purpose = self.purpose;
            let mut usage = self.usage.clone();
            let partial = self.usage_is_partial;
            let service_tier = self.service_tier.clone();
            let requested_service_tier = self.requested_service_tier.clone();
            let effective_provider = self.effective_provider().to_owned();
            let mut effective_route = self.effective_route.clone();
            let effective_account_ref = self.effective_account_ref.clone();
            let model = self
                .actual_model
                .clone()
                .or_else(|| effective_route.as_ref().map(|route| route.model_id.clone()))
                .unwrap_or_else(|| req.model_id.clone());
            if let Some(route) = effective_route.as_mut() {
                route.model_id = model.clone();
            }

            if let Some(started_at) = shadow_started_at {
                let native_json = json!({
                    "usage": usage,
                    "provider": req.provider_id.as_str(),
                    "model": &model,
                    "purpose": "prefetch",
                    "shadow_consult": true,
                    "consult_model": &model,
                    "partial": partial,
                })
                .to_string();
                return store.write_with(move |tx, _| {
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
                });
            }

            let effective_bucket = effective_route
                .as_ref()
                .and_then(|r| r.quota_bucket_id.as_deref())
                .unwrap_or(req.quota_bucket_id.as_str())
                .to_owned();
            // Adapters can echo the original logical bucket. A genuinely
            // distinct reported bucket remains more informative.
            if effective_provider != req.provider_id.as_str() {
                if let Some(observed) =
                    usage.as_mut().filter(|u| u.quota_bucket_id.as_ref() == Some(&req.quota_bucket_id))
                {
                    observed.quota_bucket_id = Some(harness_types::QuotaBucketId::new(effective_bucket.clone()));
                }
            }

            let requested_route = json!({"provider_id": req.provider_id, "model_id": req.model_id});
            let mut native_obj = serde_json::Map::new();
            native_obj.insert("usage".into(), json!(&usage));
            native_obj.insert("provider".into(), json!(&effective_provider));
            native_obj.insert("model".into(), json!(&model));
            native_obj.insert("purpose".into(), json!(purpose));
            native_obj.insert("requested_route".into(), requested_route.clone());
            native_obj.insert("effective_route".into(), json!(&effective_route));
            native_obj.insert("effective_account_ref".into(), json!(&effective_account_ref));
            if let Some((dispatch_ms, samples)) = response_facts {
                native_obj.insert("dispatch_ms".into(), json!(dispatch_ms));
                native_obj.insert("response_samples".into(), samples);
            }
            if partial {
                native_obj.insert("partial".into(), json!(true));
            }
            if service_tier.is_some() || requested_service_tier.is_some() {
                native_obj.insert("service_tier".into(), json!(&service_tier));
                native_obj.insert("requested_service_tier".into(), json!(&requested_service_tier));
            }
            let native_json = Value::Object(native_obj).to_string();

            let published_payload = usage.as_ref().filter(|_| publish).map(|usage| {
                let run = req.run_id.as_str();
                let key = req.step_id.as_str();
                let quota = usage.quota_bucket_id.as_ref().map_or(effective_bucket.as_str(), |q| q.as_str());
                json!({
                    "usage_id": format!("usage:{run}:{key}"),
                    "run_id": run,
                    "provider_id": &effective_provider,
                    "service_tier": &service_tier,
                    "requested_service_tier": &requested_service_tier,
                    "requested_route": &requested_route,
                    "effective_route": &effective_route,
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
                        "partial": partial,
                    },
                })
                .to_string()
            });

            store.write_with(move |tx, _| {
                let at = now_ms();
                // Single coalesced upsert/update for usage counters, native_json, and subagent cost_policy_json.
                upsert_usage_in_tx(
                    tx,
                    req.run_id.as_str(),
                    req.step_id.as_str(),
                    purpose,
                    &effective_provider,
                    &model,
                    &effective_bucket,
                    usage.as_ref(),
                    at,
                    &native_json,
                    purpose == "subagent",
                )?;
                if let Some(payload_str) = published_payload {
                    let sid = req.session_id.as_str();
                    let run = req.run_id.as_str();
                    let seq: i64 = tx.query_row_cached(
                        "UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
                        [sid],
                        |row| row.get(0),
                    )?;
                    tx.execute_cached(
                        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                         VALUES ('evt_' || lower(hex(randomblob(16))),?1,?2,'usage.recorded',1,?3,?4,?5)",
                        params![sid, seq, at, run, payload_str],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl Drop for RequestMeter {
    fn drop(&mut self) {
        if let Err(err) = self.persist(false) {
            eprintln!("metering request finalization failed for {}: {err}", self.request.run_id.as_str());
        }
    }
}

/// Reported main-request tokens of one run, without keepalive, prefetch and subagent rows.
pub fn summarize_run_usage_in_tx(
    tx: &Transaction<'_>,
    run_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_run_usage(tx, run_id)
}

/// See [`summarize_run_usage_in_tx`]; also usable on a read connection.
pub fn summarize_run_usage(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_main_usage(conn, ONE_RUN, run_id)
}

/// The same totals over every run of a session, including the one in progress.
pub fn summarize_session_usage(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_main_usage(conn, SESSION_RUNS, session_id)
}

const ONE_RUN: &str = "run_id = ?1";
const SESSION_RUNS: &str = "run_id IN (SELECT id FROM run WHERE session_id = ?1)";

/// Totals of the reported main requests whose run matches `runs`, a condition on `run_id` taking `?1`.
///
/// The unary `+` keeps the planner off the `usage_purpose` index. The database has no table statistics, so
/// SQLite would otherwise pick that index and walk every main request of every session, and turns finish
/// inside the write transaction. Any query that finds usage by run needs the same guard.
fn main_usage_sql(runs: &str) -> String {
    format!(
        "SELECT
            COUNT(*),
            COALESCE(SUM(input_uncached), 0),
            COALESCE(SUM(output_total), 0),
            COALESCE(SUM(cache_read), 0),
            COUNT(cache_write_total),
            COALESCE(SUM(cache_write_total), 0)
         FROM usage
         WHERE {runs} AND +purpose = 'main' AND source = 'reported'"
    )
}

fn summarize_main_usage(
    conn: &rusqlite::Connection,
    runs: &str,
    id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    let (reported_rows, uncached, output, cache_read, known_write_rows, cache_write): (i64, i64, i64, i64, i64, i64) =
        conn.prepare_cached(&main_usage_sql(runs))?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    if reported_rows == 0 {
        return Ok(None);
    }
    let tokens = |sum: i64| u64::try_from(sum).unwrap_or(0);
    Ok(Some(harness_types::TurnUsageSummary::from_parts(
        tokens(uncached),
        tokens(output),
        tokens(cache_read),
        (known_write_rows > 0).then(|| tokens(cache_write)),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrate::apply_migrations(&mut db).unwrap();
        db
    }

    fn query_plan(db: &rusqlite::Connection, sql: &str) -> String {
        db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(["id"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n")
    }

    #[test]
    fn main_usage_totals_look_rows_up_by_run() {
        let db = db();
        for runs in [ONE_RUN, SESSION_RUNS] {
            let plan = query_plan(&db, &main_usage_sql(runs));
            assert!(plan.contains("(run_id=?)"), "{plan}");
            assert!(!plan.contains("usage_purpose"), "{plan}");
        }
    }

    #[test]
    fn session_usage_adds_up_the_main_requests_of_all_its_runs() {
        let db = db();
        db.execute_batch(
            "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('w','/w','/w',1);
             INSERT INTO stream(id,kind) VALUES ('s','session'),('other','session'),('new','session');
             INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                SELECT id,'w',id,'med','med','p','m','{}','{}','{}','idle',1,1 FROM stream WHERE kind='session';
             INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms) VALUES
                ('done','s',1,'med','p','m','off','succeeded','{}','{}',1),
                ('live','s',1,'med','p','m','off','running','{}','{}',2),
                ('elsewhere','other',1,'med','p','m','off','succeeded','{}','{}',1);
             INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,purpose,input_uncached,cache_read,cache_write_total,output_total,native_json,cost_policy_json,finalized_at_ms) VALUES
                ('1','done','a','q','reported','main',100,0,900,10,'{}','{}',1),
                ('2','done','b','q','reported','main',50,1950,NULL,20,'{}','{}',1),
                ('3','live','c','q','reported','main',50,2950,0,30,'{}','{}',2),
                ('4','live','keepalive','q','reported','cache_keepalive',7,7000,0,1,'{}','{}',2),
                ('5','live','child','q','reported','subagent',7,7000,0,1,'{}','{}',2),
                ('6','live','guess','q','estimated','main',7,7000,0,1,'{}','{}',2),
                ('7','elsewhere','d','q','reported','main',7,7000,0,1,'{}','{}',1);",
        )
        .unwrap();

        let usage = summarize_session_usage(&db, "s").unwrap().unwrap();
        assert_eq!((usage.uncached_input_tokens, usage.cache_read_tokens), (200, 4_900));
        assert_eq!((usage.cache_write_tokens, usage.output_tokens), (Some(900), 60));
        assert_eq!((usage.input_tokens, usage.cache_hit_rate), (6_000, 0.8167));

        let live = summarize_run_usage(&db, "live").unwrap().unwrap();
        assert_eq!(live.cache_hit_rate, 0.9833, "one turn alone reads differently");
        assert_eq!(summarize_session_usage(&db, "new").unwrap(), None);
    }
}
