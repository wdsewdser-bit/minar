//! Quota readings of a subscription, and which of two is the newer one.

use std::sync::Mutex;

use serde_json::{json, Value};

pub(crate) struct QuotaCache {
    pub(crate) reading: Value,
    pub(crate) sample_order: Option<u128>,
}

impl Default for QuotaCache {
    fn default() -> Self {
        Self { reading: json!({"windows":[],"observed_at_ms":null,"stale":true}), sample_order: None }
    }
}

pub(crate) fn sample_order(value: &Value) -> Option<u128> {
    value["sample_order"].as_str()?.parse().ok()
}

pub(crate) fn apply_turn_sample(cache: &Mutex<QuotaCache>, value: &Value) {
    // A local superseded flag is only meaningful for legacy bridges without ordering.
    if value["stale"] == false && (sample_order(value).is_some() || value["superseded"] != true) {
        update_quota_cache(cache, value);
    }
}

pub(crate) fn update_quota_cache(cache: &Mutex<QuotaCache>, value: &Value) {
    let mut windows:Vec<Value>=value["windows"].as_array().into_iter().flatten().filter_map(|w|{
        let id=w["id"].as_str()?;
        if !matches!(id,"five_hour"|"seven_day"|"seven_day_opus"|"seven_day_sonnet"|"seven_day_oauth_apps"){return None;}
        let used=w["used_percent"].as_f64()?.clamp(0.0,100.0);
        Some(json!({"id":id,"used_percent":used,"reset_at_ms":w["reset_at_ms"].as_i64(),"observed_at_ms":w["observed_at_ms"].as_i64(),"source":if w["source"]=="claude:rate_limit_event"{"claude:rate_limit_event"}else{"claude:usage"}}))
    }).collect();
    // During hot handoff an older bridge may bundle its local cache with an
    // event. Each SDK projection stamps all windows of one update together.
    // Keep only that batch; on a mixed same-ms tie prefer the non-destructive delta.
    if windows.iter().any(|w| w["source"] == "claude:rate_limit_event") {
        let latest = windows.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
        let is_latest = |w: &Value| w["observed_at_ms"].as_i64() == latest;
        let is_event = |w: &Value| w["source"] == "claude:rate_limit_event";
        let delta = windows.iter().any(|w| is_latest(w) && is_event(w));
        windows.retain(|w| is_latest(w) && is_event(w) == delta);
    }
    let mut cache = cache.lock().expect("quota");
    let order = sample_order(value);
    match (order, cache.sample_order) {
        (Some(new), Some(old)) if new < old => return,
        (None, Some(_)) => return, // An unstamped frame cannot displace an ordered reading.
        (None, None) => {
            // Compatibility for bridges without an order: compare observation times.
            let newest = |list: &[Value]| list.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
            if matches!((newest(&windows), cache.reading["windows"].as_array().and_then(|a| newest(a))), (Some(new), Some(old)) if new < old)
            {
                return;
            }
        }
        _ => {}
    }
    if !windows.is_empty() {
        cache.sample_order = order;
    }
    let current = &mut cache.reading;
    if !windows.is_empty() {
        // claude:usage is a full snapshot: it replaces all windows, so that none stays that the plan does not have (Ultra 20x has
        // no 5 hours). A rate_limit_event has a single window and merges by id.
        // A claude:usage update is a full snapshot (Ultra 20x has no five_hour); rate_limit_event stays a per-id merge.
        let snapshot = windows.iter().any(|w| w["source"] == "claude:usage");
        let mut merged: std::collections::BTreeMap<String, Value> = if snapshot {
            Default::default()
        } else {
            current["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|w| Some((w["id"].as_str()?.to_owned(), w.clone())))
                .collect()
        };
        for w in windows {
            let id = w["id"].as_str().unwrap().to_owned();
            if merged.get(&id).is_none_or(|old| old["observed_at_ms"].as_i64() <= w["observed_at_ms"].as_i64()) {
                merged.insert(id, w);
            }
        }
        current["windows"] = json!(merged.into_values().collect::<Vec<_>>());
        current["observed_at_ms"] = json!(value["observed_at_ms"].as_i64());
    }
    current["stale"] = json!(value["stale"].as_bool().unwrap_or(true));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_cache_whitelists_fields_and_retains_last_values() {
        let cache = Mutex::new(QuotaCache::default());
        update_quota_cache(
            &cache,
            &json!({"token":"SECRET","windows":[{"id":"five_hour","used_percent":35.0,"reset_at_ms":200,"observed_at_ms":100,"source":"claude:usage","token":"SECRET"}],"observed_at_ms":100,"stale":false}),
        );
        assert!(!cache.lock().unwrap().reading.to_string().contains("SECRET"));
        update_quota_cache(&cache, &json!({"windows":[],"stale":true}));
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"][0]["used_percent"], 35.0);
        assert_eq!(v["observed_at_ms"], 100);
        assert_eq!(v["stale"], true);
    }
    /// Ultra 20x only has a weekly quota: a new claude:usage snapshot without five_hour removes the old one. Rate limit events
    /// still merge by id.
    #[test]
    fn ultra_snapshot_without_five_hour_drops_stale_window() {
        let cache = Mutex::new(QuotaCache::default());
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"five_hour","used_percent":35.0,"observed_at_ms":100,"source":"claude:usage"},{"id":"seven_day","used_percent":10.0,"observed_at_ms":100,"source":"claude:usage"}],"observed_at_ms":100,"stale":false}),
        );
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"seven_day","used_percent":12.0,"observed_at_ms":200,"source":"claude:usage"}],"observed_at_ms":200,"stale":false}),
        );
        {
            let v = &cache.lock().unwrap().reading;
            let ids: Vec<&str> = v["windows"].as_array().unwrap().iter().map(|w| w["id"].as_str().unwrap()).collect();
            assert_eq!(ids, vec!["seven_day"]);
        }
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"seven_day_opus","used_percent":5.0,"observed_at_ms":300,"source":"claude:rate_limit_event"}],"observed_at_ms":300,"stale":false}),
        );
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"].as_array().unwrap().len(), 2);
    }
    /// The old reading of an idle session's process must not replace a newer one.
    #[test]
    fn superseded_turn_sample_does_not_replace_account_reading() {
        let cache = Mutex::new(QuotaCache::default());
        let w = |id: &str, used: f64, at: i64| json!({"id":id,"used_percent":used,"observed_at_ms":at,"source":"claude:usage"});
        apply_turn_sample(
            &cache,
            &json!({"windows":[w("five_hour",28.0,100),w("seven_day",53.0,100)],"observed_at_ms":100,"stale":false}),
        );
        apply_turn_sample(
            &cache,
            &json!({"windows":[w("five_hour",21.0,200)],"observed_at_ms":200,"stale":false,"superseded":true}),
        );
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"].as_array().unwrap().len(), 2);
        assert_eq!(v["windows"][0]["used_percent"], 28.0);
        assert_eq!(v["windows"][1]["used_percent"], 53.0);
        assert_eq!(v["observed_at_ms"], 100);
    }
    #[test]
    fn account_promotes_newest_started_sample_in_either_reply_order() {
        let reading = |order: &str, observed: u64, values: &[(&str, f64)]| {
            json!({
                "sample_order": order, "observed_at_ms": observed, "stale": false,
                "windows": values.iter().map(|(id, used)| json!({
                    "id": id, "used_percent": used, "reset_at_ms": null, "observed_at_ms": observed, "source": "claude:usage"
                })).collect::<Vec<_>>()
            })
        };
        // Separate bridges need not flag each other's samples as superseded.
        for old_replies_first in [true, false] {
            let old = reading("9999999999999999", if old_replies_first { 100 } else { 200 }, &[("five_hour", 21.0)]);
            let new = reading(
                "10000000000000000",
                if old_replies_first { 200 } else { 100 },
                &[("five_hour", 28.0), ("seven_day", 53.0)],
            );
            let replies = if old_replies_first { [&old, &new] } else { [&new, &old] };
            for promote in [update_quota_cache, apply_turn_sample] {
                let cache = Mutex::new(QuotaCache::default());
                for sample in replies {
                    promote(&cache, sample);
                }
                let account = &cache.lock().unwrap().reading;
                assert_eq!(account["windows"], new["windows"]);
                assert_eq!(account["observed_at_ms"], new["observed_at_ms"]);
            }
        }
    }
    #[test]
    fn older_snapshot_does_not_replace_newer_reading() {
        let cache = Mutex::new(QuotaCache::default());
        let frame = |used: f64, at: i64, stale: bool| json!({"windows":[{"id":"five_hour","used_percent":used,"observed_at_ms":at,"source":"claude:usage"}],"observed_at_ms":at,"stale":stale});
        update_quota_cache(&cache, &frame(41.0, 200, false));
        update_quota_cache(&cache, &frame(5.0, 100, true));
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"][0]["used_percent"], 41.0);
        assert_eq!(v["observed_at_ms"], 200);
        assert_eq!(v["stale"], false);
    }
    #[test]
    fn weekly_event_from_another_bridge_does_not_republish_its_old_five_hour_reading() {
        let usage = |id: &str, used: f64, at: i64| {
            json!({
                "id": id, "used_percent": used, "observed_at_ms": at,
                "reset_at_ms": at + 18_000_000, "source": "claude:usage"
            })
        };
        let frame = |at: i64, windows: Vec<Value>| {
            json!({
                "sample_order": at.to_string(), "observed_at_ms": at, "stale": false, "windows": windows
            })
        };
        let old = usage("five_hour", 35.0, 100);
        let new = usage("five_hour", 95.0, 200);
        let weekly = json!({
            "id": "seven_day", "used_percent": 13.0, "observed_at_ms": 300,
            "reset_at_ms": 600_000_300, "source": "claude:rate_limit_event"
        });
        // A running pre-update bridge may still bundle cached windows into a delta.
        for delta in [
            vec![weekly.clone()],
            vec![old.clone(), weekly.clone()],
            vec![usage("five_hour", 35.0, 300), weekly.clone()],
        ] {
            let cache = Mutex::new(QuotaCache::default());
            update_quota_cache(&cache, &frame(100, vec![old.clone()]));
            update_quota_cache(&cache, &frame(200, vec![new.clone(), usage("seven_day", 12.0, 200)]));
            update_quota_cache(&cache, &frame(300, delta));
            {
                let reading = &cache.lock().unwrap().reading;
                assert_eq!(reading["windows"], json!([new, weekly]));
                assert_eq!(reading["observed_at_ms"], 300);
                assert_eq!(reading["stale"], false);
            }
            // A later real usage response omitting five_hour still removes it.
            let full = usage("seven_day", 14.0, 400);
            let mut cached_event = weekly.clone();
            cached_event["id"] = json!("seven_day_opus");
            update_quota_cache(&cache, &frame(400, vec![cached_event, full.clone()]));
            assert_eq!(cache.lock().unwrap().reading["windows"], json!([full]));
        }
    }
}
