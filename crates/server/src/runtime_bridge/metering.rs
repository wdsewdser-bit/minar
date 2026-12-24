//! Usage RPC projection, with per-session cache and context metrics.

use super::*;

#[derive(Clone)]
pub(super) struct UsageProjection {
    revision: String,
    provider: String,
    model: String,
    tokens: Option<u64>,
    source: String,
    observed_at_ms: Value,
    last_cache_activity_ms: Option<i64>,
}

struct LiveCacheDbSnapshot {
    meta_record: Option<String>,
    active_run: Option<(String, i64)>,
    active_run_activity_ms: Option<i64>,
    active_run_usage: Option<harness_types::TurnUsageSummary>,
    session_usage: Option<harness_types::TurnUsageSummary>,
    keepalive_hit_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedCacheStatus {
    pub(crate) turn_running: bool,
    pub(crate) cache_status: &'static str,
    pub(crate) last_activity_ms: Option<i64>,
    pub(crate) ttl_secs: u64,
    pub(crate) ttl_ms: i64,
    pub(crate) expires_at_ms: Option<i64>,
    pub(crate) remaining_ms: Option<i64>,
    pub(crate) cache_backend: Option<String>,
}

/// Pure resolution of live prompt-cache freshness across meta baseline, live keeper status,
/// verified keepalive probes, and active-turn real request activity (`context.usage` / `usage.recorded`).
/// Never reports a stale pre-turn expired `0` while a turn is actively running.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_live_cache_status(
    now_ms: i64,
    ttl_secs: u64,
    turn_running: bool,
    active_run_started_ms: Option<i64>,
    active_run_activity_ms: Option<i64>,
    meta_record: Option<&Value>,
    projection_last_activity_ms: Option<i64>,
    live_status: Option<&Value>,
    keepalive_hit_ms: Option<i64>,
    current_provider: &str,
) -> ResolvedCacheStatus {
    let ttl_ms = (ttl_secs as i64).saturating_mul(1000);
    let mut best_last: Option<i64> = None;
    let mut best_expires: Option<i64> = None;
    let mut cache_backend: Option<String> = None;

    let mut consider = |at_ms: Option<i64>, exp_ms: Option<i64>, backend: Option<&str>| {
        let Some(at) = at_ms.or_else(|| exp_ms.map(|e| e.saturating_sub(ttl_ms))) else {
            return;
        };
        let exp = exp_ms.unwrap_or_else(|| at.saturating_add(ttl_ms));
        if best_last.is_none_or(|prev| at >= prev) {
            best_last = Some(at);
            best_expires = Some(exp);
            if let Some(b) = backend {
                cache_backend = Some(b.to_owned());
            }
        }
    };

    // 1. Durable baseline from last completed turn (validated against projection so revert/handoff resets clear it).
    // Ignore legacy rows written with `ttl_secs = 0` (`expires_at_ms <= at_ms`) so they report `unknown`, not `expired`.
    if let Some(record) = meta_record.filter(|r| {
        projection_last_activity_ms.is_some()
            && r["at_ms"].as_i64() == projection_last_activity_ms
            && r["expires_at_ms"]
                .as_i64()
                .zip(r["at_ms"].as_i64())
                .is_some_and(|(exp, at)| exp > at)
    }) {
        consider(
            record["at_ms"].as_i64(),
            record["expires_at_ms"].as_i64(),
            record["provider_id"].as_str(),
        );
    }

    // 2. Live in-memory keeper status published by the SessionActor.
    if let Some(status) = live_status {
        let status_ttl_ms = status["ttl_secs"]
            .as_u64()
            .filter(|&s| s > 0)
            .map(|s| (s as i64).saturating_mul(1000))
            .unwrap_or(ttl_ms);
        let status_last = status["last_activity_ms"].as_i64();
        let status_exp = status["expires_at_ms"].as_i64();
        let derived_last = status_last.or_else(|| status_exp.map(|e| e.saturating_sub(status_ttl_ms)));
        let derived_exp = status_exp.or_else(|| status_last.map(|a| a.saturating_add(status_ttl_ms)));
        consider(derived_last, derived_exp, None);
    }

    // 3. Verified succeeded keepalive hit after the last cache reset.
    if let Some(hit_ms) = keepalive_hit_ms {
        consider(Some(hit_ms), Some(hit_ms.saturating_add(ttl_ms)), Some(current_provider));
    }

    // 4. Live real request activity from the currently running turn (`context.usage` / `usage.recorded`).
    if turn_running {
        if let Some(live_ms) = active_run_activity_ms {
            consider(Some(live_ms), Some(live_ms.saturating_add(ttl_ms)), Some(current_provider));
        }
    }

    if turn_running {
        let has_in_turn_activity = best_last
            .is_some_and(|at| active_run_started_ms.is_none_or(|start| at >= start));
        let prior_still_warm = best_expires.is_some_and(|exp| exp > now_ms);
        let (expires_at_ms, remaining_ms) = if has_in_turn_activity || prior_still_warm {
            (
                best_expires,
                best_expires.map(|exp| exp.saturating_sub(now_ms).max(0)),
            )
        } else {
            // Prior pre-turn baseline already expired (or absent) and this turn's first step
            // has not emitted usage yet: never emit stale `0` (which signals expired).
            (None, None)
        };
        ResolvedCacheStatus {
            turn_running: true,
            cache_status: "active_turn",
            last_activity_ms: if has_in_turn_activity || prior_still_warm {
                best_last
            } else {
                None
            },
            ttl_secs,
            ttl_ms,
            expires_at_ms,
            remaining_ms,
            cache_backend,
        }
    } else {
        let remaining_ms = best_expires.map(|exp| exp.saturating_sub(now_ms).max(0));
        let cache_status = match remaining_ms {
            Some(ms) if ms > 0 => "warm",
            Some(_) => "expired",
            None => "unknown",
        };
        ResolvedCacheStatus {
            turn_running: false,
            cache_status,
            last_activity_ms: best_last,
            ttl_secs,
            ttl_ms,
            expires_at_ms: best_expires,
            remaining_ms,
            cache_backend,
        }
    }
}

impl RuntimeService {
    fn session_usage_projection(&self, sid: &str) -> Result<UsageProjection> {
        let (revision, provider, model): (i64, String, String) = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT st.last_seq, s.backend_id, s.model_id FROM session s
                JOIN stream st ON st.id=s.id WHERE s.id=?1 AND s.state<>'deleted'")?;
            let mut rows = q.query([sid])?;
            let row = rows.next()?.ok_or_else(|| harness_store::StoreError::NotFound {
                entity: "session", id: sid.to_owned(),
            })?;
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        let revision = revision.to_string();
        if let Some(hit) = self.usage_projections.lock().expect("usage projections").get(sid)
            .filter(|p| p.revision == revision && p.provider == provider && p.model == model).cloned()
        {
            return Ok(hit);
        }
        let (session, last_cache_activity_ms) = self.session_get_with_cache_activity(json!({"session_id":sid}))?;
        let usage = &session["context_usage"];
        let projection = UsageProjection {
            revision: session["view_revision"].as_str().unwrap_or_default().to_owned(),
            provider: session["summary"]["backend"].as_str().unwrap_or_default().to_owned(),
            model: session["summary"]["model"].as_str().unwrap_or_default().to_owned(),
            tokens: usage["context_tokens"].as_u64(),
            source: usage["source"].as_str().unwrap_or("none").to_owned(),
            observed_at_ms: usage["observed_at_ms"].clone(),
            last_cache_activity_ms,
        };
        let mut cache = self.usage_projections.lock().expect("usage projections");
        if cache.len() >= 128 && !cache.contains_key(sid) { cache.clear(); }
        cache.insert(sid.to_owned(), projection.clone());
        Ok(projection)
    }

    fn load_live_cache_db(&self, sid: &str, provider: &str) -> Result<LiveCacheDbSnapshot> {
        let sid_owned = sid.to_owned();
        let prov_owned = provider.to_owned();
        Ok(self.store.read_with(move |c| {
            let meta_record: Option<String> = c
                .query_row(
                    "SELECT (SELECT value_json FROM meta WHERE key=?1)",
                    [format!("cache_activity:{sid_owned}")],
                    |r| r.get(0),
                )
                .ok()
                .flatten();

            let active_run: Option<(String, i64)> = {
                let mut q = c.prepare_cached(
                    "SELECT id, started_at_ms FROM run
                     WHERE session_id=?1 AND state IN ('starting','running','gated','stopping')
                     ORDER BY started_at_ms DESC LIMIT 1",
                )?;
                let mut rows = q.query([&sid_owned])?;
                match rows.next()? {
                    Some(row) => Some((row.get(0)?, row.get(1)?)),
                    None => None,
                }
            };

            let active_run_activity_ms: Option<i64> = if let Some((ref run_id, _)) = active_run {
                c.query_row(
                    "SELECT MAX(COALESCE(json_extract(payload_json,'$.observed_at_ms'), at_ms))
                     FROM event
                     WHERE stream_id=?1 AND run_id=?2
                       AND type IN ('context.usage', 'usage.recorded')",
                    (&sid_owned, run_id),
                    |r| r.get(0),
                )
                .ok()
                .flatten()
            } else {
                None
            };

            let active_run_usage = active_run
                .as_ref()
                .and_then(|(run_id, _)| harness_store::metering::summarize_run_usage(c, run_id).ok().flatten());
            let session_usage = harness_store::metering::summarize_session_usage(c, &sid_owned)?;

            let keepalive_hit_ms: Option<i64> = c
                .query_row(
                    "SELECT MAX(e.at_ms) FROM event e
                     WHERE e.stream_id=?1 AND e.type='cache.keepalive'
                       AND json_extract(e.payload_json,'$.status')='succeeded'
                       AND json_extract(e.payload_json,'$.hit')=1
                       AND json_extract(e.payload_json,'$.child_session_id') IS NULL
                       AND json_extract(e.payload_json,'$.provider')=?2
                       AND e.seq > COALESCE((
                           SELECT MAX(a.seq) FROM event a
                           WHERE a.stream_id=?1 AND a.type='context.activated'
                             AND json_extract(a.payload_json,'$.reason') IN ('skeletal_handoff','rewind_squash','revert')
                       ), 0)",
                    (&sid_owned, &prov_owned),
                    |r| r.get(0),
                )
                .ok()
                .flatten();

            Ok(LiveCacheDbSnapshot {
                meta_record,
                active_run,
                active_run_activity_ms,
                active_run_usage,
                session_usage,
                keepalive_hit_ms,
            })
        })?)
    }

    pub fn usage_get(&self, params: Value) -> Result<Value> {
        let mut result = crate::usage::get(&self.registry, params["refresh"] == true);
        result["cache_ttl_remaining_ms"] = Value::Null;
        result["cache_remaining_ms"] = Value::Null;
        result["cache_last_activity_ms"] = Value::Null;
        result["cache_ttl_ms"] = Value::Null;
        result["cache_expires_at_ms"] = Value::Null;
        result["turn_running"] = json!(false);
        result["cache_status"] = json!("unknown");

        let live_status = params["session_id"].as_str().and_then(|sid| {
            self.registry
                .cache_keepalive
                .status
                .lock()
                .expect("cache status")
                .get(sid)
                .cloned()
        });
        result["cache_keepalive"] = live_status
            .clone()
            .unwrap_or_else(|| json!({"state":"stopped","reason":"awaiting_baseline"}));

        if let Some(sid) = params["session_id"].as_str() {
            if let Some(quota) = turn_quota::recent(&self.store, sid) {
                result["turn_quota"] = quota;
            }
            let children = self
                .registry
                .cache_keepalive
                .child_parents
                .lock()
                .expect("child parents")
                .iter()
                .filter(|(_, p)| p.as_str() == sid)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            result["cache_keepalive_subagents"] = json!(children
                .into_iter()
                .map(|id| json!({"child_session_id":id,"status":self.registry.cache_keepalive.status.lock().expect("cache status").get(&id).cloned()}))
                .collect::<Vec<_>>());

            let projection = self.session_usage_projection(sid)?;
            let provider = projection.provider.as_str();
            let last_cache_activity_ms = projection.last_cache_activity_ms;
            let kind = self
                .registry
                .list_entries()
                .into_iter()
                .find(|p| p.id == provider)
                .map(|p| p.kind)
                .unwrap_or_default();
            let class = crate::usage::provider_class(&kind);

            let ttl_secs = live_status
                .as_ref()
                .and_then(|s| s["ttl_secs"].as_u64())
                .filter(|&s| s > 0)
                .unwrap_or_else(|| self.registry.effective_cache_ttl_secs(provider, &projection.model));

            let db_snap = self.load_live_cache_db(sid, provider)?;
            let pending_sub = self
                .pending_submissions
                .lock()
                .expect("pending")
                .get(sid)
                .copied()
                .unwrap_or(0)
                > 0;
            let status_says_running = live_status
                .as_ref()
                .is_some_and(|s| s["turn_running"] == true || s["reason"] == "turn_running");
            let turn_running = db_snap.active_run.is_some() || pending_sub || status_says_running;

            let parsed_meta = db_snap
                .meta_record
                .as_deref()
                .and_then(|r| serde_json::from_str::<Value>(r).ok());

            let resolved = resolve_live_cache_status(
                auth::now_ms(),
                ttl_secs,
                turn_running,
                db_snap.active_run.as_ref().map(|(_, started)| *started),
                db_snap.active_run_activity_ms,
                parsed_meta.as_ref(),
                last_cache_activity_ms,
                live_status.as_ref(),
                db_snap.keepalive_hit_ms,
                provider,
            );

            if class == "agy" {
                result["cache_keepalive"] = json!({
                    "state": "stopped",
                    "reason": if resolved.turn_running {
                        "turn_running"
                    } else {
                        "AGY 不支持已验证的无历史续期，已停用保活；禁止向原会话追加保活问答"
                    },
                    "ttl_secs": resolved.ttl_secs,
                    "ttl_source": "default",
                    "count": 0,
                    "max_idle_keepalives": 1
                });
            }
            if class == "claude-bridge"
                && self
                    .registry
                    .claude_bridge()
                    .is_some_and(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli)
            {
                result["cache_keepalive"] = json!({
                    "state": "stopped",
                    "reason": if resolved.turn_running {
                        "turn_running"
                    } else {
                        "交互式 Claude CLI 无可验证的分叉保活，已停用"
                    },
                    "ttl_secs": resolved.ttl_secs,
                    "count": 0
                });
            }

            // Enrich `cache_keepalive` and top-level usage fields consistently.
            if let Some(ka) = result["cache_keepalive"].as_object_mut() {
                if resolved.turn_running
                    && ka.get("reason").and_then(Value::as_str) == Some("awaiting_baseline")
                {
                    ka.insert("reason".into(), json!("turn_running"));
                }
                ka.insert("turn_running".into(), json!(resolved.turn_running));
                ka.insert("cache_status".into(), json!(resolved.cache_status));
                ka.insert("last_activity_ms".into(), json!(resolved.last_activity_ms));
                ka.insert("ttl_secs".into(), json!(resolved.ttl_secs));
                ka.insert("ttl_ms".into(), json!(resolved.ttl_ms));
                ka.insert("remaining_ms".into(), json!(resolved.remaining_ms));
                ka.insert("expires_at_ms".into(), json!(resolved.expires_at_ms));
            }

            result["cache_ttl_remaining_ms"] = json!(resolved.remaining_ms);
            result["cache_remaining_ms"] = json!(resolved.remaining_ms);
            result["cache_last_activity_ms"] = json!(resolved.last_activity_ms);
            result["cache_ttl_ms"] = json!(resolved.ttl_ms);
            result["cache_expires_at_ms"] = json!(resolved.expires_at_ms);
            result["turn_running"] = json!(resolved.turn_running);
            result["cache_status"] = json!(resolved.cache_status);
            if let Some(active_usage) = db_snap.active_run_usage {
                result["active_turn_usage"] = json!(active_usage);
            }
            if let Some(session_usage) = db_snap.session_usage {
                result["session_usage"] = json!(session_usage);
            }
            if let Some(backend) = resolved.cache_backend {
                result["cache_backend"] = json!(backend);
            }

            let buckets: Vec<Value> = result["quota_buckets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| match class {
                    "agy" => b["provider_id"] == "agy",
                    "claude-bridge" => b["provider_id"] == "claude-bridge",
                    "gpt" => b["provider_id"] == "chatgpt",
                    _ => false,
                })
                .map(|b| b["quota_bucket_id"].clone())
                .collect();
            result["current_provider"] = json!({"provider_id":provider,"provider_class":class,"quota_bucket_ids":buckets,"selection_status":self.registry.selection_status(provider),"cache_only":class=="custom_api"});
            // Window limits and provider availability are live settings, not part of the cached history projection.
            result["context_usage"] = match projection.tokens {
                Some(tokens) => self.registry.context_usage_value(provider, &projection.model, tokens, &projection.source),
                None => self.registry.empty_context_usage_value(provider, &projection.model),
            };
            result["context_usage"]["observed_at_ms"] = projection.observed_at_ms;
            result["context_usage_view_revision"] = json!(projection.revision);
            if let Ok(Some(ev_meter)) = self.store.evidence_read_meter(sid) {
                result["evidence_read"] = ev_meter;
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod active_cache_tests {
    use super::*;

    #[test]
    fn active_turn_with_expired_pre_turn_baseline_never_reports_zero_or_expired() {
        let now = 10_000_000_i64;
        let old_at = now - 7_200_000; // 2 hours ago (expired for 1h TTL)
        let meta = json!({
            "at_ms": old_at,
            "expires_at_ms": old_at + 3_600_000,
            "provider_id": "claude-bridge",
        });
        let stale_keeper = json!({
            "state": "stopped",
            "reason": "turn_running",
            "expires_at_ms": old_at + 3_600_000,
            "ttl_secs": 3600,
        });

        // Case 1: Active turn just started, no usage event yet -> remaining_ms is None (NOT 0!), cache_status is active_turn.
        let before_step1 = resolve_live_cache_status(
            now,
            3600,
            true,
            Some(now - 5_000),
            None,
            Some(&meta),
            Some(old_at),
            Some(&stale_keeper),
            None,
            "claude-bridge",
        );
        assert!(before_step1.turn_running);
        assert_eq!(before_step1.cache_status, "active_turn");
        assert_eq!(before_step1.remaining_ms, None);
        assert_eq!(before_step1.expires_at_ms, None);

        // Case 2: Active turn emitted context.usage 3s ago -> remaining_ms is fresh (~3597s), NOT expired!
        let step1_ms = now - 3_000;
        let after_step1 = resolve_live_cache_status(
            now,
            3600,
            true,
            Some(now - 10_000),
            Some(step1_ms),
            Some(&meta),
            Some(old_at),
            Some(&stale_keeper),
            None,
            "claude-bridge",
        );
        assert!(after_step1.turn_running);
        assert_eq!(after_step1.cache_status, "active_turn");
        assert_eq!(after_step1.last_activity_ms, Some(step1_ms));
        assert_eq!(after_step1.remaining_ms, Some(3_597_000));
        assert_eq!(after_step1.ttl_ms, 3_600_000);

        // Case 3: Idle after TTL passed -> honestly reports expired with 0 remaining.
        let idle_expired = resolve_live_cache_status(
            now,
            3600,
            false,
            None,
            None,
            Some(&meta),
            Some(old_at),
            None,
            None,
            "claude-bridge",
        );
        assert!(!idle_expired.turn_running);
        assert_eq!(idle_expired.cache_status, "expired");
        assert_eq!(idle_expired.remaining_ms, Some(0));

        // Case 4: Idle with verified keepalive hit 20s ago -> warm!
        let hit_at = now - 20_000;
        let idle_warm = resolve_live_cache_status(
            now,
            3600,
            false,
            None,
            None,
            Some(&meta),
            Some(old_at),
            None,
            Some(hit_at),
            "claude-bridge",
        );
        assert!(!idle_warm.turn_running);
        assert_eq!(idle_warm.cache_status, "warm");
        assert_eq!(idle_warm.last_activity_ms, Some(hit_at));
        assert_eq!(idle_warm.remaining_ms, Some(3_580_000));

        // Case 5: Legacy broken ChatGPT row (`expires_at_ms == at_ms`, ttl=0 bug) -> reports unknown, NOT expired!
        let broken_meta = json!({
            "at_ms": now - 5_000,
            "expires_at_ms": now - 5_000,
            "provider_id": "chatgpt",
        });
        let legacy_zero_ttl = resolve_live_cache_status(
            now,
            3600,
            false,
            None,
            None,
            Some(&broken_meta),
            Some(now - 5_000),
            None,
            None,
            "chatgpt",
        );
        assert_eq!(legacy_zero_ttl.cache_status, "unknown");
        assert_eq!(legacy_zero_ttl.remaining_ms, None);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_get_reports_active_turn_fresh_cache_and_ignores_zero_provider_ttl() {
        use super::super::w11_review_tests::{command, Fixture};
        let f = Fixture::new();
        let sid = f.create();

        struct ZeroCacheTtlProvider;
        impl RequestProvider for ZeroCacheTtlProvider {
            fn capabilities(&self) -> RequestCapabilities {
                RequestCapabilities {
                    cache_ttl_secs: 0,
                    ..Default::default()
                }
            }
            fn prepare(
                &self,
                _req: PreparedRequest,
            ) -> std::result::Result<harness_types::WireRequest, ProviderError> {
                unreachable!()
            }
            fn start(
                &self,
                _wire: harness_types::WireRequest,
                _cancel: CancellationToken,
            ) -> harness_providers::BoxFuture<
                std::result::Result<harness_providers::ModelStream, ProviderError>,
            > {
                unreachable!()
            }
        }

        // Register a ChatGPT-kind provider whose adapter reports cache_ttl_secs = 0 (legacy adapter bug):
        // effective_cache_ttl_secs must ignore 0 and resolve to the 3600s ChatGPT default.
        f.service.registry.register(ProviderEntry {
            id: "chatgpt-zero-cap".into(),
            kind: "chatgpt".into(),
            base_url: "https://chatgpt.com".into(),
            models: vec!["gpt-6.3-astra".into()],
            has_key: true,
            provider: Some(Arc::new(ZeroCacheTtlProvider)),
        });
        assert_eq!(
            f.service
                .registry
                .effective_cache_ttl_secs("chatgpt-zero-cap", "gpt-6.3-astra"),
            3600
        );

        // Seed an expired pre-turn cache_activity row from 2 hours ago, then start an active turn
        // that pauses mid-stream so we can inspect live `usage.get`.
        let old_at = auth::now_ms() - 7_200_000;
        let sid_clone = sid.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                let rec = json!({
                    "at_ms": old_at,
                    "expires_at_ms": old_at + 300_000,
                    "provider_id": "test",
                })
                .to_string();
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)",
                    (format!("cache_activity:{sid_clone}"), rec),
                )?;
                // An earlier finished turn that read 10% of its input from the cache.
                tx.execute(
                    "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
                     VALUES('earlier-turn',?1,1,'med','test','one','off','succeeded','{}','{}',?2,?2)",
                    (&sid_clone, old_at),
                )?;
                tx.execute(
                    "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_read,cache_write_total,output_total,native_json,cost_policy_json,finalized_at_ms,purpose)
                     VALUES('u-earlier','earlier-turn','req-1','test:default','reported',9000,1000,0,100,'{}','{}',?1,'main')",
                    [old_at],
                )?;
                Ok(())
            })
            .unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta {
                text: "streaming".into(),
            },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    "active-cache-run",
                    json!({
                        "session_id": sid,
                        "skip_prefetch": true,
                        "content": [{"type": "text", "text": "hello"}]
                    }),
                ),
            )
            .await
            .unwrap();

        let run_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = f.model.started_requests.lock().unwrap().first().cloned() {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // While turn is actively running before step 1 finishes: NEVER report expired / 0!
        let live_before = f.service.usage_get(json!({"session_id": sid})).unwrap();
        assert_eq!(live_before["turn_running"], true);
        assert_eq!(live_before["cache_status"], "active_turn");
        assert_eq!(live_before["cache_keepalive"]["turn_running"], true);
        assert_eq!(live_before["cache_keepalive"]["cache_status"], "active_turn");
        assert_ne!(
            live_before["cache_ttl_remaining_ms"],
            json!(0),
            "active turn must never report 0 (expired) from stale pre-turn cache"
        );
        assert_eq!(live_before["active_turn_usage"], Value::Null);
        assert_eq!(live_before["session_usage"]["cache_hit_rate"], json!(0.1));

        // Simulate a live context.usage event arriving during the active turn -> remaining_ms refreshes!
        let fresh_ms = auth::now_ms();
        append_observed_event(
            &f.service.dispatcher,
            &sid,
            "context.usage",
            Some(&run_id),
            json!({
                "context_tokens": 100_000,
                "provider_id": "test",
                "model_id": "one",
                "source": "reported_canonical",
                "observed_at_ms": fresh_ms
            }),
            None,
            fresh_ms,
        );
        // Seed a live reported main-request usage row for the in-progress run -> usage.get exposes active_turn_usage!
        let rid_u = run_id.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_write_5m,cache_write_1h,cache_read,output_total,reasoning_output_subset,native_json,cost_policy_json,finalized_at_ms,purpose,provider_id,model_id,cache_write_total,cache_write_30m,cache_write_12h)
                     VALUES('u-live-1',?1,'req-live-1','test:default','reported',1000,500,0,9000,300,0,'{}','{}',?2,'main','test','one',500,0,0)",
                    (&rid_u, fresh_ms),
                )?;
                Ok(())
            })
            .unwrap();

        let live_after = f.service.usage_get(json!({"session_id": sid})).unwrap();
        assert_eq!(live_after["turn_running"], true);
        assert_eq!(live_after["cache_status"], "active_turn");
        assert_eq!(live_after["cache_last_activity_ms"], json!(fresh_ms));
        let rem = live_after["cache_ttl_remaining_ms"].as_i64().unwrap();
        assert!(rem > 250_000 && rem <= 300_000, "expected fresh remaining_ms, got {rem}");
        assert_eq!(live_after["cache_remaining_ms"], live_after["cache_ttl_remaining_ms"]);
        assert_eq!(live_after["cache_keepalive"]["remaining_ms"], live_after["cache_ttl_remaining_ms"]);
        assert_eq!(live_after["active_turn_usage"]["input_tokens"], json!(10_500));
        assert_eq!(live_after["active_turn_usage"]["cache_read_tokens"], json!(9_000));
        assert_eq!(live_after["active_turn_usage"]["cache_write_tokens"], json!(500));
        assert_eq!(live_after["active_turn_usage"]["output_tokens"], json!(300));
        assert_eq!(live_after["active_turn_usage"]["cache_hit_rate"], json!(0.8571));
        assert_eq!(live_after["session_usage"]["input_tokens"], json!(20_500));
        assert_eq!(live_after["session_usage"]["cache_read_tokens"], json!(10_000));
        assert_eq!(live_after["session_usage"]["cache_hit_rate"], json!(0.4878));

        gate.notify_one();
        f.finalized(&sid).await;
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn system_health_rpc_returns_real_disk_sqlite_and_hot_deploy_telemetry() {
        use super::super::w11_review_tests::Fixture;
        let f = Fixture::new();
        let mut hosts = Vec::new();
        let mut origins = Vec::new();
        crate::auth::Allowlist::add_loopback(8787, &mut hosts, &mut origins);
        let allowlist = crate::auth::Allowlist::new(hosts, origins).unwrap();

        let bare_server =
            crate::Server::new(f.service.store.clone(), allowlist.clone()).unwrap();
        let bare_health = crate::rpc::dispatch(&bare_server, &f.admin, "system.health", json!({}))
            .await
            .unwrap();
        assert_eq!(bare_health["ok"], true);
        assert_eq!(bare_health["database"]["schema_version"], 35);
        assert_eq!(bare_health["database"]["read_pool_size"], 8);
        assert!(bare_health["database"]["db_bytes"].as_u64().unwrap() > 0);
        assert_eq!(bare_health["hot_deploy_ready"], true);

        let server = crate::Server::new(f.service.store.clone(), allowlist)
            .unwrap()
            .with_runtime(f.service.clone());
        let health = crate::rpc::dispatch(&server, &f.admin, "system.health", json!({}))
            .await
            .unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["database"]["schema_version"], 35);
        assert_eq!(health["database"]["read_pool_size"], 8);
        assert!(health["database"]["db_bytes"].as_u64().unwrap() > 0);
        assert_eq!(health["hot_deploy_ready"], true);
        assert_eq!(health["hot_draining"], false);
        assert_eq!(health["hot_deploy_blockers"], json!([]));
        assert_eq!(health["running_background_jobs"], 0);
        assert_eq!(health["running_daemons"], 0);
        assert_eq!(health["running_subagents"], 0);
        assert!(!health["disks"]["volumes"].as_array().unwrap().is_empty());
        assert_eq!(
            health["disks"]["warn_threshold_bytes"],
            harness_store::writer::WARN_FREE_BYTES_DEFAULT
        );
        assert_eq!(
            health["disks"]["fail_closed_threshold_bytes"],
            harness_store::writer::FAIL_CLOSED_FREE_BYTES_DEFAULT
        );
    }
}
