//! 配额快照与未知状态 / Quota snapshots and unknown states.
use crate::runtime_bridge::ProviderRegistry;
use harness_providers::agy_bridge::AgyQuotaSnapshot;
use serde_json::{json, Value};

pub fn get(registry: &ProviderRegistry, refresh: bool) -> Value {
    registry.chatgpt.request_usage();
    let cache = registry.agy_usage(refresh);
    let mut result = report(cache.as_ref().and_then(|c| c.snapshot.as_ref()));
    if let Some(at) = cache.as_ref().and_then(|c| c.observed_at_ms) {
        for bucket in result["quota_buckets"].as_array_mut().into_iter().flatten() {
            for window in bucket["windows"].as_array_mut().into_iter().flatten() {
                window["observed_at_ms"] = json!(at);
            }
        }
    }
    let claude = registry.claude_bridge().map(|b| b.cached_usage());
    if let Some(bucket) =
        result["quota_buckets"].as_array_mut().and_then(|b| b.iter_mut().find(|b| b["provider_id"] == "claude-bridge"))
    {
        if let Some(cache) = &claude {
            bucket["windows"] = cache["windows"].clone();
            bucket["observed_at_ms"] = cache["observed_at_ms"].clone();
            bucket["stale"] = cache["stale"].clone();
        }
    }
    result["unknown_fields"]["claude"] =
        json!(claude.as_ref().is_none_or(|c| c["windows"].as_array().is_none_or(|a| a.is_empty())));
    let quota = registry.chatgpt.quota_snapshot();
    let stale = quota.observed_at_ms.is_none_or(|at| crate::auth::now_ms().saturating_sub(at) > 300_000);
    result["quota_buckets"].as_array_mut().unwrap().push(json!({"quota_bucket_id":"gpt:subscription","provider_id":"chatgpt","provider_class":"gpt","label":"GPT subscription","windows":quota.windows,"observed_at_ms":quota.observed_at_ms,"stale":stale,"unavailable_reason":if quota.windows.is_empty(){Some("No data yet")}else{None}}));
    let reason = unavailable_reason(cache.as_ref().and_then(|c| c.error.as_deref()));
    for bucket in result["quota_buckets"].as_array_mut().into_iter().flatten() {
        if bucket["windows"].as_array().is_none_or(|w| w.is_empty()) {
            bucket["unavailable_reason"] = json!(if bucket["provider_id"] == "agy" {
                reason
            } else if bucket["provider_id"] == "chatgpt" {
                "No data yet"
            } else {
                "The quota of the subscription is not known yet; it is read after a Claude turn"
            });
        }
    }
    for bucket in result["quota_buckets"].as_array_mut().into_iter().flatten() {
        bucket["provider_class"] = json!(if bucket["provider_id"] == "agy" {
            "agy"
        } else if bucket["provider_id"] == "chatgpt" {
            "gpt"
        } else {
            "claude-bridge"
        });
        for (field, id) in [("five_hour", "five_hour"), ("weekly", "seven_day")] {
            if bucket.get(field).is_none() {
                let window = bucket["windows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|w| {
                        if bucket["provider_id"] == "chatgpt" {
                            w["limit_id"] == "codex"
                                && w["window_minutes"].as_u64() == Some(if field == "five_hour" { 300 } else { 10080 })
                        } else if bucket["provider_id"] == "agy" {
                            w["window_minutes"].as_u64() == Some(if field == "five_hour" { 300 } else { 10080 })
                        } else {
                            w["id"] == id
                        }
                    })
                    .cloned();
                bucket[field] =
                    window.unwrap_or_else(|| json!({"used_percent":null,"reset_at_ms":null,"observed_at_ms":null}));
            }
        }
    }
    result["stale"] = json!(cache.as_ref().is_none_or(|c| c.stale));
    result["refreshing"] = json!(cache.as_ref().is_some_and(|c| c.refreshing));
    result["unknown_fields"]["chatgpt"] = json!(quota.windows.is_empty());
    result
}

pub(crate) fn provider_class(kind: &str) -> &'static str {
    match kind {
        "claude" | "claude-bridge" => "claude-bridge",
        "chatgpt" | "codex" | "gpt" => "gpt",
        "agy" => "agy",
        _ => "custom_api",
    }
}
fn unavailable_reason(error: Option<&str>) -> &'static str {
    match error.map(str::to_lowercase) {
        Some(e) if e.contains("timeout") || e.contains("timed out") || e.contains("deadline") => {
            "The quota query timed out"
        }
        Some(e) if e.contains("auth required") => "AGY is not signed in",
        Some(e) if e.contains("auth") || e.contains("401") || e.contains("login") => {
            "The login for the quota query failed"
        }
        Some(_) => "The quota query failed",
        None => "The quota is not known yet",
    }
}
fn report(snapshot: Option<&AgyQuotaSnapshot>) -> Value {
    let mut buckets = Vec::new();
    {
        let (id, label, quota) = ("agy:gemini", "AGY Gemini", snapshot.map(|s| &s.gemini));
        let windows: Vec<Value> = quota
            .into_iter()
            .flat_map(|q| [q.five_hour.as_ref(), q.weekly.as_ref()])
            .flatten()
            .map(|w| {
                let window_minutes = match w.window.as_str() {
                    "5h" => Some(300u64),
                    "weekly" => Some(10080u64),
                    _ => None,
                };
                json!({
                    "id": w.id,
                    "source": "agy:/usage",
                    "observed_at_ms": crate::auth::now_ms(),
                    "used_percent": (1.0 - w.remaining_fraction).clamp(0.0, 1.0) * 100.0,
                    "reset_at_ms": harness_providers::parse_quota_reset_time(&w.reset_time),
                    "window_minutes": window_minutes,
                })
            })
            .collect();
        buckets.push(json!({"quota_bucket_id": id, "provider_id": "agy", "label": label, "windows": windows}));
    }
    // 订阅没有可靠配额来源；空窗口明确表示未知 / No reliable subscription quota source: empty windows mean unknown.
    buckets.push(
        json!({"quota_bucket_id":"claude:weekly", "provider_id":"claude-bridge", "label":"Claude", "windows":[]}),
    );
    json!({"quota_buckets":buckets, "unknown_fields":{"agy":snapshot.is_none_or(|s| s.gemini.five_hour.is_none() && s.gemini.weekly.is_none()), "claude":true}})
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// 每个登录目录回答自己的剩余额度，并记下探测次数；默认登录剩 0.9。
    /// Every login directory reports its own remaining quota and counts the probe; the default login has 0.9 left.
    #[derive(Default)]
    pub(crate) struct PerAccount(pub(crate) AtomicUsize);
    impl harness_providers::AgyCommandRunner for PerAccount {
        fn version(&self, _: &Path) -> Result<String, harness_types::ProviderError> {
            Ok("fake".into())
        }
        fn usage(&self, _: &Path) -> Result<String, harness_types::ProviderError> {
            unreachable!()
        }
        fn usage_for_account(
            &self,
            _: &Path,
            dir: Option<&Path>,
            _: &tokio_util::sync::CancellationToken,
            _: std::time::Duration,
        ) -> Result<String, harness_types::ProviderError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let left = match dir.and_then(Path::file_name).and_then(|name| name.to_str()) {
                None => 0.9,
                Some("slot-high") => 0.05,
                Some("slot-a") => 0.25,
                Some(_) => 0.75,
            };
            Ok(json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[
                {"id":"gemini-5h","window":"5h","remaining_fraction":left,"reset_time":"2100-01-01T00:00:00Z"}]}]}}})
            .to_string())
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), harness_types::ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<harness_providers::SpawnedAgyTurn, harness_types::ProviderError> {
            unreachable!()
        }
    }

    /// 账号表里依次放这些账号，第一个在用 / An account list holding these accounts, the first one active.
    pub(crate) fn write_agy_accounts(root: &Path, keys: &[&str]) {
        for key in keys {
            std::fs::create_dir_all(root.join(format!("slot-{key}"))).unwrap();
        }
        std::fs::create_dir_all(root).unwrap();
        let accounts: Vec<Value> =
            keys.iter().map(|key| json!({"key":key,"slot":format!("slot-{key}"),"email":null})).collect();
        std::fs::write(root.join("index.json"), json!({"accounts":accounts,"active":keys.first()}).to_string())
            .unwrap();
    }

    #[tokio::test]
    async fn usage_reports_the_agy_account_in_use_and_never_another_login() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let mut registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        let root = dir.path().join("accounts");
        write_agy_accounts(&root, &["a", "b"]);
        let accounts = || Arc::new(harness_providers::agy_accounts::AgyAccountSession::with_root(root.clone(), None));
        registry.agy_accounts = accounts();
        let bridge =
            Arc::new(harness_providers::AgyBridge::with_runner(Default::default(), Arc::new(PerAccount::default())));
        registry.set_agy_bridge(Arc::clone(&bridge));
        bridge.query_usage().await.unwrap();
        for (key, used) in [("a", 75.0), ("b", 25.0)] {
            registry.agy_accounts.switch_account(key).unwrap();
            get(&registry, false);
            bridge.query_usage_for(Some(&root.join(format!("slot-{key}")))).await.unwrap();
            assert_eq!(get(&registry, false)["quota_buckets"][0]["windows"][0]["used_percent"], used, "{key}");
        }
        // 账号表读不出时显示未知，不拿默认登录的额度顶替。
        // An unreadable account list means unknown, never the quota of the default login.
        std::fs::write(root.join("index.json"), "{").unwrap();
        registry.agy_accounts = accounts();
        assert_eq!(get(&registry, false)["unknown_fields"]["agy"], true);
        bridge.shutdown(std::time::Duration::from_secs(1)).await;
    }

    #[test]
    fn e_usage_timeout_is_not_auth_failure() {
        assert_eq!(unavailable_reason(Some("agy usage deadline exceeded")), "The quota query timed out");
        assert_eq!(unavailable_reason(Some("HTTP 401 unauthorized")), "The login for the quota query failed");
        assert_eq!(
            unavailable_reason(Some(
                "provider auth required: agy usage failed: Error: Please sign in to view account usage."
            )),
            "AGY is not signed in"
        );
        assert_eq!(unavailable_reason(None), "The quota is not known yet");
    }
    #[tokio::test]
    async fn usage_missing_cli_is_unknown_without_error() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        registry.set_agy_bridge(Arc::new(harness_providers::AgyBridge::new(harness_providers::AgyBridgeConfig {
            agy_bin: Some(dir.path().join("missing-agy.exe")),
            ..Default::default()
        })));
        let r = get(&registry, false);
        assert_eq!(r["unknown_fields"]["agy"], true);
        assert!(r.get("error").is_none());
        let bridge = registry.agy_bridge().unwrap();
        assert!(bridge.query_usage().await.is_err());
        let completed = get(&registry, false);
        assert_eq!(completed["refreshing"], false);
        assert_eq!(completed["stale"], true);
        bridge.shutdown(std::time::Duration::from_secs(1)).await;
    }
    #[test]
    fn malformed_window_is_unknown_and_argon_bucket_is_excluded() {
        let raw = json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":null}]},{"name":"Argon Models","buckets":[{"id":"argon-weekly","window":"weekly","remaining_fraction":0.75}]}]}}});
        let snapshot = harness_providers::agy_bridge::parse_agy_usage_json(&raw.to_string()).unwrap();
        let r = report(Some(&snapshot));
        let buckets = r["quota_buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|b| b["quota_bucket_id"] != "agy:argon"));
        assert_eq!(r["quota_buckets"][0]["windows"], json!([]));
        assert_eq!(r["unknown_fields"]["agy"], true);
    }
    #[test]
    fn usage_unknown_is_not_an_rpc_error() {
        let r = report(None);
        let buckets = r["quota_buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|b| b["quota_bucket_id"] != "agy:argon"));
        assert_eq!(r["quota_buckets"][0]["windows"], json!([]));
        assert_eq!(r["unknown_fields"]["agy"], true);
        assert!(r.get("error").is_none());
    }
    #[test]
    fn usage_maps_gemini_bucket_excludes_argon_and_keeps_claude_unknown() {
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
        let buckets = r["quota_buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|b| b["quota_bucket_id"] != "agy:argon"));
        assert_eq!(r["quota_buckets"][0]["quota_bucket_id"], "agy:gemini");
        assert_eq!(r["quota_buckets"][0]["windows"][0]["used_percent"], 25.0);
        assert_eq!(r["quota_buckets"][0]["windows"][0]["reset_at_ms"], 1893456000000_i64);
        assert_eq!(r["quota_buckets"][0]["windows"][0]["window_minutes"], 10080);
        assert_eq!(r["quota_buckets"][1]["quota_bucket_id"], "claude:weekly");
        assert_eq!(r["quota_buckets"][1]["windows"], json!([]));
    }
}
