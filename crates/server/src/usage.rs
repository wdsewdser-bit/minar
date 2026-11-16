//! 配额快照与未知状态 / Quota snapshots and unknown states.
use crate::runtime_bridge::ProviderRegistry;
use harness_providers::agy_bridge::AgyQuotaSnapshot;
use serde_json::{json, Value};

pub async fn get(registry: &ProviderRegistry) -> Value {
    let snapshot = match registry.agy_bridge() {
        Some(bridge) => match tokio::time::timeout(std::time::Duration::from_secs(20), bridge.query_usage()).await {
            Ok(Ok(snapshot)) => Some(snapshot),
            _ => None,
        },
        None => None,
    };
    report(snapshot.as_ref())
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
        "quota_buckets":buckets, "unknown_fields":{"agy":snapshot.is_none(), "claude":true}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn usage_missing_cli_is_unknown_without_error() {
        use std::sync::Arc;
        let dir=tempfile::tempdir().unwrap();
        let store=harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry=ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        registry.set_agy_bridge(Arc::new(harness_providers::AgyBridge::new(harness_providers::AgyBridgeConfig {
            agy_bin:Some(dir.path().join("missing-agy.exe")), ..Default::default()
        })));
        let r=get(&registry).await;
        assert_eq!(r["unknown_fields"]["agy"],true);
        assert!(r.get("error").is_none());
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
        let bucket = |id: &str, remaining| AgyBucketQuota { bucket_id: QuotaBucketId::new(id), five_hour: None,
            weekly: Some(QuotaWindow {id:id.into(), name:id.into(), window:"weekly".into(), remaining_fraction:remaining, reset_time:"2030-01-01T00:00:00Z".into()}) };
        let s = AgyQuotaSnapshot { gemini:bucket("agy:gemini",0.75), argon:bucket("agy:argon",0.5),raw_groups:Value::Null };
        let r = report(Some(&s));
        assert_eq!(r["quota_buckets"][0]["windows"][0]["used_percent"],25.0);
        assert_eq!(r["quota_buckets"][1]["windows"][0]["used_percent"],50.0);
        assert_eq!(r["quota_buckets"][2]["windows"],json!([]));
    }
}
