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

    pub fn usage_get(&self, params: Value) -> Result<Value> {
        let mut result = crate::usage::get(&self.registry);
        result["cache_ttl_remaining_ms"] = Value::Null;
        result["cache_keepalive"] = params["session_id"]
            .as_str()
            .and_then(|sid| {
                self.registry
                    .cache_keepalive
                    .status
                    .lock()
                    .expect("cache status")
                    .get(sid)
                    .cloned()
            })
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
            result["cache_keepalive_subagents"]=json!(children.into_iter().map(|id|json!({"child_session_id":id,"status":self.registry.cache_keepalive.status.lock().expect("cache status").get(&id).cloned()})).collect::<Vec<_>>());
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
            if class == "agy" {
                result["cache_keepalive"] = json!({"state":"stopped","reason":"AGY 不支持已验证的无历史续期，已停用保活；禁止向原会话追加保活问答","ttl_secs":300,"ttl_source":"default","count":0,"max_idle_keepalives":1});
            }
            if class == "claude-bridge" && self.registry.claude_bridge().is_some_and(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli) {
                result["cache_keepalive"] = json!({"state":"stopped","reason":"交互式 Claude CLI 无可验证的分叉保活，已停用","count":0});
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

            let record: Option<String> = self.store.read_with(|c| {
                let mut q = c.prepare("SELECT value_json FROM meta WHERE key=?1")?;
                let mut rows = q.query([format!("cache_activity:{sid}")])?;
                Ok(if let Some(row) = rows.next()? {
                    Some(row.get(0)?)
                } else {
                    None
                })
            })?;
            if let Some(record) = record
                .and_then(|r| serde_json::from_str::<Value>(&r).ok())
                .filter(|r| {
                    r["at_ms"].as_i64() == last_cache_activity_ms
                        && last_cache_activity_ms.is_some()
                })
            {
                if let Some(expires) = record["expires_at_ms"].as_i64() {
                    result["cache_ttl_remaining_ms"] = json!((expires - auth::now_ms()).max(0));
                    result["cache_backend"] = record["provider_id"].clone();
                }
            }
        }
        if let Some(expires) = result["cache_keepalive"]["expires_at_ms"].as_i64() {
            result["cache_ttl_remaining_ms"] = json!((expires - auth::now_ms()).max(0));
        }
        Ok(result)
    }
}
