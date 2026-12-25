/// Knows these keys only, and waits for an answer until something must be hanging.
fn patient_backend(keys: &[&str]) -> DecisionBackend {
    let backend = DecisionBackend::default();
    let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
    backend.set_key_source(Arc::new(move |_| keys.clone()));
    backend.set_request_limit(Duration::from_secs(60));
    backend
}

#[test]
fn keys_of_the_process_count_when_the_user_has_none() {
    std::env::set_var("HARNESS_TEST_PROCESS_KEY", "first");
    std::env::set_var("HARNESS_TEST_PROCESS_KEY_2", " ");
    std::env::set_var("HARNESS_TEST_PROCESS_KEY_3", "third");
    std::env::set_var("HARNESS_TEST_PROCESS_KEY_4", "first");
    let config = DecisionConfig { api_key_env: "HARNESS_TEST_PROCESS_KEY".into(), ..Default::default() };
    assert_eq!(config.keys(), ["first", "third"]);
}

/// After the cache expired nobody waits for the key: the old one is used and the new one read in the background.
#[tokio::test]
async fn stale_key_cache_is_served_immediately_and_refreshed_in_background() {
    let backend = patient_backend(&["new-key"]);
    let config = DecisionConfig::default();
    let gen = backend.config_gen.load(std::sync::atomic::Ordering::SeqCst);
    let old = Instant::now().checked_sub(Duration::from_secs(120)).unwrap();
    *backend.key_cache.lock().unwrap() = Some((gen, old, vec!["stale-key".into()]));
    assert!(backend.cached_keys().is_none(), "fresh path must treat it as expired");
    // The old key can only come from the cache: a lookup finds the new one.
    assert_eq!(backend.stale_keys_refreshing(&config), Some(vec!["stale-key".to_owned()]));
    let refreshed = async {
        while backend.key_refreshing.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), refreshed).await.expect("the refresh ends");
    let (g, at, keys) = backend.key_cache.lock().unwrap().clone().unwrap();
    assert_eq!(g, gen);
    assert!(at.elapsed() < Duration::from_secs(60), "background refresh must restamp the cache");
    assert_eq!(keys, ["new-key"]);
    // The keys of older settings are never served.
    backend.config_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert!(backend.stale_keys_refreshing(&config).is_none());
}

use super::questions::normalize_score;
use super::*;

#[test]
fn pacific_reset_uses_dst_rules_not_a_fixed_utc_offset() {
    for (at, expected) in [
        ("2026-07-01T12:00:00Z", "2026-07-02T07:00:00Z"),
        ("2026-11-01T07:30:00Z", "2026-11-02T08:00:00Z"),
        ("2026-03-08T08:30:00Z", "2026-03-09T07:00:00Z"),
    ] {
        let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis();
        assert_eq!(next_pacific_midnight_ms(parse(at)), parse(expected));
    }
}
#[test]
fn score_normalization_validates_and_clamps_to_unit_interval() {
    let q3 = json!({"type":"score","instructions":"rel","criteria":["Irrelevant","Supporting","Necessary"]});
    assert!((normalize_score(&q3, &json!({"type":"score","score":1.969})).unwrap() - 0.9845).abs() < 1e-12);
    assert_eq!(normalize_score(&q3, &json!({"type":"score","score":2.0+5e-7})), Some(1.0));
    assert_eq!(normalize_score(&q3, &json!({"type":"score","score":-5e-7})), Some(0.0));
    assert_eq!(normalize_score(&q3, &json!({"type":"score","score":2.5})), None);
    assert_eq!(normalize_score(&q3, &json!({"type":"score","score":-0.5})), None);
    assert_eq!(normalize_score(&q3, &json!({"type":"score","score":Value::Null})), None);
    let q4 = json!({"type":"score","instructions":"rel","criteria":["0","1","2","3"]});
    assert!((normalize_score(&q4, &json!({"type":"score","score":1.5})).unwrap() - 0.5).abs() < 1e-12);
}
#[tokio::test]
async fn decide_turn_and_audit_record_normalized_unit_scores_and_reject_out_of_range() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn serve_once(body_json: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let resp=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body_json.len(),body_json);
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        (endpoint, task)
    }
    let payload=json!({"answers":{"prefetch":{"type":"noul","noul":0.92},"file_3":{"type":"score","score":1.969},"anchor_0":{"type":"score","score":2.0+5e-7}}}).to_string();
    let (ep, task) = serve_once(payload).await;
    let backend = patient_backend(&["fixture-unit-key"]);
    backend.configure(DecisionConfig { endpoint: ep, prefetch_backend: "gemini".into(), ..Default::default() });
    let audits = Arc::new(Mutex::new(Vec::new()));
    let sink = audits.clone();
    backend.set_audit_sink(Arc::new(move |a| sink.lock().unwrap().push(a)));
    let res = backend
        .decide_turn(
            "s1".into(),
            "inspect".into(),
            [("file_3".into(), "f3".into())].into(),
            [("anchor_0".into(), "a0".into())].into(),
        )
        .await;
    task.abort();
    let DecisionResult::Available(td) = res else {
        panic!("expected available");
    };
    assert!((td.file_scores["file_3"] - 0.9845).abs() < 1e-12);
    assert!((0.0..=1.0).contains(&td.file_scores["file_3"]));
    assert_eq!(td.anchor_scores["anchor_0"], 1.0);
    let audit_list = std::mem::take(&mut *audits.lock().unwrap());
    let completed = audit_list.iter().find(|a| a.phase == "completed").expect("completed audit");
    let logged = completed.result["answers"]["file_3"].as_f64().expect("audit file_3");
    assert!((logged - 0.9845).abs() < 1e-12, "audit must record normalized 0..1 score, got {logged}");
    assert_eq!(completed.result["answers"]["anchor_0"].as_f64(), Some(1.0));

    let bad_payload =
        json!({"answers":{"prefetch":{"type":"noul","noul":0.9},"file_3":{"type":"score","score":2.5}}}).to_string();
    let (ep2, task2) = serve_once(bad_payload).await;
    backend.configure(DecisionConfig { endpoint: ep2, prefetch_backend: "gemini".into(), ..Default::default() });
    let bad = backend
        .decide_turn("s1".into(), "inspect".into(), [("file_3".into(), "f3".into())].into(), BTreeMap::new())
        .await;
    task2.abort();
    assert!(matches!(&bad, DecisionResult::Unavailable(reason) if reason == "决策响应格式无效"), "{bad:?}");
}

/// Repeated calls send one request; a disabled backend (low, the default) sends none.
#[tokio::test]
async fn warm_up_is_throttled_and_never_runs_when_the_backend_is_disabled() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    async fn counting_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        });
        (url, hits, task)
    }
    let (endpoint, hits, task) = counting_server().await;
    let enabled = patient_backend(&["warm-unit-key"]);
    *enabled.config.lock().unwrap() =
        DecisionConfig { endpoint: endpoint.clone(), prefetch_backend: "gemini".into(), ..Default::default() };
    enabled.warm_spawn().expect("enabled backend warms once").await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1, "the warm request must reach the decision host once");
    for _ in 0..4 {
        assert!(enabled.warm_spawn().is_none(), "calls inside the throttle window must not spawn another warm-up");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "throttled calls must not open a second connection");
    let disabled = patient_backend(&["warm-unit-key"]);
    *disabled.config.lock().unwrap() = DecisionConfig { endpoint, ..Default::default() };
    assert!(disabled.warm_spawn().is_none(), "a disabled decision backend must not warm");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a disabled backend must never issue a request");
    task.abort();
}

#[test]
fn a_key_state_is_saved_without_blocking_its_readers() {
    let backend = Arc::new(DecisionBackend::default());
    let saves = Arc::new(Mutex::new(Vec::new()));
    let (reader, log) = (Arc::downgrade(&backend), Arc::clone(&saves));
    let save = move |states: &KeyStates| {
        log.lock().unwrap().push((states.len(), reader.upgrade().unwrap().states.try_lock().is_ok()));
        Ok(())
    };
    backend.set_key_state_store(KeyStates::new(), Arc::new(save));
    for key in ["a", "b"] {
        backend.remember_key_state(key.into(), KeyState::default()).unwrap();
    }
    assert_eq!(*saves.lock().unwrap(), [(1, true), (2, true)]);
}

#[tokio::test]
async fn tier_score_question_populates_and_401_rotates_keys() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    let seen_keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_keys);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            loop {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(at) = raw.windows(4).position(|s| s == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..at]);
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if raw.len() >= at + 4 + len {
                        break;
                    }
                }
            }
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let at = raw.windows(4).position(|s| s == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&raw[..at]);
            let key = head
                .lines()
                .find_map(|l| {
                    l.to_lowercase()
                        .strip_prefix("x-goog-api-key:")
                        .map(|_| l.split_once(':').unwrap().1.trim().to_owned())
                })
                .unwrap_or_default();
            seen_clone.lock().unwrap().push(key);
            let body: Value = serde_json::from_slice(&raw[at + 4..]).unwrap();
            assert_eq!(body["questions"]["tier_score"]["type"], "score");
            if attempt == 0 {
                let _ = sock
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await;
            } else {
                let resp = json!({
                    "answers": {
                        "prefetch": { "type": "noul", "noul": 0.2 },
                        "tier": { "type": "choice", "choice": "up" },
                        "confidence": { "type": "noul", "noul": 0.85 },
                        "tier_score": { "type": "score", "score": 1.5 }
                    }
                })
                .to_string();
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", resp.len(), resp).as_bytes()).await;
            }
        }
    });
    let backend = patient_backend(&["bad-key-1", "good-key-2"]);
    backend.configure(DecisionConfig {
        endpoint,
        prefetch_backend: "gemini".into(),
        auto_tier: true,
        ..Default::default()
    });
    let res = backend
        .decide_turn_with_selection(
            "s-rot".into(),
            "hard task".into(),
            BTreeMap::new(),
            BTreeMap::new(),
            Some(harness_types::auto_tier::AutoTierMode::Tier),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(60), task).await.expect("two requests").unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(*seen_keys.lock().unwrap(), vec!["bad-key-1", "good-key-2"]);
    let DecisionResult::Available(td) = res else {
        panic!("expected Available after 401 rotation, got {res:?}");
    };
    assert_eq!(td.tier_score, Some(0.75));
}

#[test]
fn long_unicode_and_escaped_text_keeps_only_tail_within_api_byte_limit() {
    let text = format!("{}接下来运行测试", "旧".repeat(50000));
    let input = early_stop_input(&"用".repeat(5000), &text);
    let data: Value = serde_json::from_str(&input).unwrap();
    assert_eq!(data["terminal_assistant_text"].as_str().unwrap().chars().count(), EARLY_STOP_FINAL_CHARS);
    assert!(data["terminal_assistant_text"].as_str().unwrap().ends_with("接下来运行测试"));
    assert_eq!(data["user_request"].as_str().unwrap().chars().count(), EARLY_STOP_USER_CHARS);
    assert!(input.len() < 65536);
    assert!(early_stop_input(&"\0".repeat(100000), &"\0".repeat(100000)).len() < 65536);
}
