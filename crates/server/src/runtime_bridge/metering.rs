//! Usage RPC projection, with per-session cache and context metrics.

use super::*;

impl RuntimeService {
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
            let session = self.session_get(json!({"session_id":sid}))?;
            let provider = session["summary"]["backend"].as_str().unwrap_or("");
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
            result["current_provider"] = json!({"provider_id":provider,"provider_class":class,"quota_bucket_ids":buckets,"selection_status":session["summary"]["selection_status"],"cache_only":class=="custom_api"});
            result["context_usage"] = session["context_usage"].clone();
            result["context_usage_view_revision"] = session["view_revision"].clone();
            if let Ok(Some(ev_meter)) = self.store.evidence_read_meter(sid) {
                result["evidence_read"] = ev_meter;
            }

            let context = harness_runtime::reconstruct_session_context_from_events(
                &self.store,
                &SessionId::new(sid),
            )
            .map_err(runtime_rpc_error)?;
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
                    r["at_ms"].as_i64() == context.last_cache_activity_ms
                        && context.last_cache_activity_ms.is_some()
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
