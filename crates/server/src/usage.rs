//! 配额快照与未知状态 / Quota snapshots and unknown states.
use crate::runtime_bridge::ProviderRegistry;
use harness_providers::agy_bridge::AgyQuotaSnapshot;
use serde_json::{json, Value};

pub fn get(registry: &ProviderRegistry) -> Value {
    registry.chatgpt.request_usage();
    let cache = registry.agy_bridge().map(|bridge| bridge.cached_usage());
    let mut result = report(cache.as_ref().and_then(|c| c.snapshot.as_ref()));
    if let Some(at) = cache.as_ref().and_then(|c| c.observed_at_ms) {
        for bucket in result["quota_buckets"].as_array_mut().into_iter().flatten() {
            for window in bucket["windows"].as_array_mut().into_iter().flatten() {
                window["observed_at_ms"] = json!(at);
            }
        }
    }
    let reason=unavailable_reason(cache.as_ref().and_then(|c|c.error.as_deref()));
    for bucket in result["quota_buckets"].as_array_mut().into_iter().flatten() {
        if bucket["windows"].as_array().is_none_or(|w|w.is_empty()) {
            bucket["unavailable_reason"]=json!(if bucket["provider_id"]=="agy" {reason} else {"Claude SDK 未提供订阅额度接口"});
        }
    }
    result["stale"] = json!(cache.as_ref().is_none_or(|c| c.stale));
    result["refreshing"] = json!(cache.as_ref().is_some_and(|c| c.refreshing));
    let quota=registry.chatgpt.quota.lock().unwrap().clone();
    let stale=quota.observed_at_ms.is_none_or(|at|crate::auth::now_ms().saturating_sub(at)>300_000);
    result["quota_buckets"].as_array_mut().unwrap().push(json!({"quota_bucket_id":"chatgpt:subscription","provider_id":"chatgpt","label":"ChatGPT","windows":quota.windows,"observed_at_ms":quota.observed_at_ms,"stale":stale,"unavailable_reason":if quota.observed_at_ms.is_none(){Some("尚未取得 ChatGPT 响应额度")}else{None}}));
    result["unknown_fields"]["chatgpt"]=json!(quota.windows.is_empty());
    result
}

fn unavailable_reason(error:Option<&str>)->&'static str {
    match error.map(str::to_lowercase) {
        Some(e) if e.contains("timeout")||e.contains("timed out")||e.contains("deadline")=>"额度查询超时",
        Some(e) if e.contains("auth")||e.contains("401")||e.contains("login")=>"额度查询登录失败",
        Some(_)=>"额度查询失败",None=>"尚未取得额度数据",
    }
}
fn report(snapshot: Option<&AgyQuotaSnapshot>) -> Value {
    let mut buckets = Vec::new();
    for (id, label, quota) in [
        ("agy:gemini", "AGY Gemini", snapshot.map(|s| &s.gemini)),
        ("agy:argon", "AGY Argon", snapshot.map(|s| &s.argon)),
    ] {
        let windows: Vec<Value> = quota.into_iter().flat_map(|q| [q.five_hour.as_ref(), q.weekly.as_ref()]).flatten().map(|w| json!({
            "id": w.id, "source":"agy:/usage", "observed_at_ms":crate::auth::now_ms(), "used_percent": (1.0 - w.remaining_fraction).clamp(0.0, 1.0) * 100.0,
            "reset_at_ms": null,
        })).collect();
        buckets.push(json!({"quota_bucket_id": id, "provider_id": "agy", "label": label, "windows": windows}));
    }
    // 订阅没有可靠配额来源；空窗口明确表示未知 / No reliable subscription quota source: empty windows mean unknown.
    buckets.push(json!({"quota_bucket_id":"claude:weekly", "provider_id":"claude-bridge", "label":"Claude", "windows":[]}));
    json!({"reported":{}, "estimated":{}, "saved_by_squash":0, "saved_by_prefetch":0,
        "quota_buckets":buckets, "unknown_fields":{"agy":snapshot.is_none_or(|s| s.gemini.five_hour.is_none() && s.gemini.weekly.is_none() || s.argon.five_hour.is_none() && s.argon.weekly.is_none()), "claude":true}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn e_usage_timeout_is_not_auth_failure() {
        assert_eq!(unavailable_reason(Some("agy usage deadline exceeded")),"额度查询超时");
        assert_eq!(unavailable_reason(Some("HTTP 401 unauthorized")),"额度查询登录失败");
        assert_eq!(unavailable_reason(None),"尚未取得额度数据");
    }
    #[tokio::test]
    async fn usage_missing_cli_is_unknown_without_error() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store =
            harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        registry.set_agy_bridge(Arc::new(harness_providers::AgyBridge::new(
            harness_providers::AgyBridgeConfig {
                agy_bin: Some(dir.path().join("missing-agy.exe")),
                ..Default::default()
            },
        )));
        let r = get(&registry);
        assert_eq!(r["unknown_fields"]["agy"], true);
        assert!(r.get("error").is_none());
        let bridge = registry.agy_bridge().unwrap();
        assert!(bridge.query_usage().await.is_err());
        let completed = get(&registry);
        assert_eq!(completed["refreshing"], false);
        assert_eq!(completed["stale"], true);
        bridge.shutdown(std::time::Duration::from_secs(1)).await;
    }
    #[test]
    fn malformed_window_is_unknown_and_other_bucket_survives() {
        let raw = json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":null}]},{"name":"Argon Models","buckets":[{"id":"argon-weekly","window":"weekly","remaining_fraction":0.75}]}]}}});
        let snapshot =
            harness_providers::agy_bridge::parse_agy_usage_json(&raw.to_string()).unwrap();
        let r = report(Some(&snapshot));
        assert_eq!(r["quota_buckets"][0]["windows"], json!([]));
        assert_eq!(r["quota_buckets"][1]["windows"][0]["used_percent"], 25.0);
        assert_eq!(r["unknown_fields"]["agy"], true);
    }
    #[test]
    fn usage_unknown_is_not_an_rpc_error() {
        let r = report(None);
        assert_eq!(r["quota_buckets"].as_array().unwrap().len(), 3);
        assert_eq!(r["quota_buckets"][0]["windows"], json!([]));
        assert_eq!(r["unknown_fields"]["agy"], true);
        assert!(r.get("error").is_none());
    }
    #[test]
    fn usage_maps_both_buckets_and_keeps_claude_unknown() {
        use harness_providers::agy_bridge::{AgyBucketQuota, QuotaWindow};
        use harness_types::QuotaBucketId;
        let bucket = |id: &str, remaining| AgyBucketQuota {
            bucket_id: QuotaBucketId::new(id),
            five_hour: None,
            weekly: Some(QuotaWindow {
                id: id.into(),
                name: id.into(),
                window: "weekly".into(),
                remaining_fraction: remaining,
                reset_time: "2030-01-01T00:00:00Z".into(),
            }),
        };
        let s = AgyQuotaSnapshot {
            gemini: bucket("agy:gemini", 0.75),
            argon: bucket("agy:argon", 0.5),
            raw_groups: Value::Null,
        };
        let r = report(Some(&s));
        assert_eq!(r["quota_buckets"][0]["windows"][0]["used_percent"], 25.0);
        assert_eq!(r["quota_buckets"][1]["windows"][0]["used_percent"], 50.0);
        assert_eq!(r["quota_buckets"][2]["windows"], json!([]));
    }
}
