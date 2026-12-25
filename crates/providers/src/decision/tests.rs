use super::questions::normalize_score;
use super::request::{answers_to, rest_after_quota};
use super::*;
use crate::scripted_api::{header, ScriptedApi};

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
    let payload=json!({"answers":{"prefetch":{"type":"noul","noul":0.92},"file_3":{"type":"score","score":1.969},"anchor_0":{"type":"score","score":2.0+5e-7}}}).to_string();
    let api = ScriptedApi::new([("200 OK", payload)]).await;
    let backend = patient_backend(&["fixture-unit-key"]);
    backend.configure(DecisionConfig {
        endpoint: api.url.clone(),
        prefetch_backend: "gemini".into(),
        ..Default::default()
    });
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
    api.requests().await;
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
    let api = ScriptedApi::new([("200 OK", bad_payload)]).await;
    backend.configure(DecisionConfig {
        endpoint: api.url.clone(),
        prefetch_backend: "gemini".into(),
        ..Default::default()
    });
    let bad = backend
        .decide_turn("s1".into(), "inspect".into(), [("file_3".into(), "f3".into())].into(), BTreeMap::new())
        .await;
    api.requests().await;
    assert!(
        matches!(&bad, DecisionResult::Unavailable(reason) if reason == "The response of the decision API has a wrong format"),
        "{bad:?}"
    );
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
    let answers = json!({
        "answers": {
            "prefetch": { "type": "noul", "noul": 0.2 },
            "tier": { "type": "choice", "choice": "up" },
            "confidence": { "type": "noul", "noul": 0.85 },
            "tier_score": { "type": "score", "score": 1.5 }
        }
    });
    let api = ScriptedApi::new([("401 Unauthorized", "{}".into()), ("200 OK", answers.to_string())]).await;
    let backend = patient_backend(&["bad-key-1", "good-key-2"]);
    backend.configure(DecisionConfig {
        endpoint: format!("{}/v1beta/decisions", api.url),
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
    let requests = api.requests().await;
    let keys: Vec<_> = requests.iter().filter_map(|request| header(request, "x-goog-api-key")).collect();
    assert_eq!(keys, ["bad-key-1", "good-key-2"]);
    for request in &requests {
        assert!(request.starts_with("POST /v1beta/decisions "), "{request}");
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["questions"]["tier_score"]["type"], "score");
    }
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

/// A key that ran into its quota rests; only the daily quota lasts until midnight in California.
#[test]
fn a_key_rests_as_long_as_its_quota_says() {
    let now = 1_782_907_200_000;
    let quota = |id: &str| json!({"error": {"details": [{"violations": [{"quotaId": id}]}, {"retryDelay": "7s"}]}});
    let rest = |answer: String| {
        let state = rest_after_quota(answer.as_bytes(), now);
        (state.exhausted_until_ms, state.cooldown_until_ms)
    };
    assert_eq!(rest(quota("RequestsPerDayPerProject").to_string()), (next_pacific_midnight_ms(now), 0));
    assert_eq!(rest(quota("RequestsPerMinute").to_string()), (0, now + 7_000));
    assert_eq!(rest("no JSON".into()), (0, now + 60_000));
}

/// Each of these keys is asked once; one that rests is not asked again.
#[tokio::test]
async fn a_question_goes_to_the_next_key_until_all_rest() {
    let api = ScriptedApi::new([("429 Too Many Requests", "{}"), ("403 Forbidden", "{}")]).await;
    let backend = patient_backend(&["first-key", "second-key"]);
    backend.configure(DecisionConfig { endpoint: api.url.clone(), ..Default::default() });
    let audits = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&audits);
    backend.set_audit_sink(Arc::new(move |audit| sink.lock().unwrap().push(audit)));
    let question = || json!({"q": {"type": "noul"}});
    let reason = |answer| match answer {
        DecisionResult::Unavailable(reason) => reason,
        DecisionResult::Available(answers) => panic!("no key can answer: {answers}"),
    };
    assert_eq!(reason(backend.request("text".into(), question()).await), "The key is not valid (403)");
    assert_eq!(api.requests().await.len(), 2);
    let rest = reason(backend.request("text".into(), question()).await);
    assert_eq!(rest, "All keys are cooling down or used up for today; the decision API is not used this time");

    let seen = std::mem::take(&mut *audits.lock().unwrap());
    let seen: Vec<_> =
        seen.iter().map(|a| (a.phase, a.key_index, a.rotated, a.result["http_status"].as_u64())).collect();
    let attempts = [("attempt", Some(1), false, Some(429)), ("attempt", Some(2), true, Some(403))];
    assert_eq!(seen[..2], attempts);
    assert_eq!(seen[2..], [("completed", Some(2), true, None), ("completed", None, false, None)]);
}

#[test]
fn an_answer_that_does_not_fit_its_question_is_refused() {
    let questions = json!({
        "yes": {"type": "noul"},
        "size": {"type": "score", "criteria": ["small", "large"]},
        "way": {"type": "choice", "criteria": {"up": "", "down": ""}},
    });
    let good = json!({
        "yes": {"type": "noul", "noul": 0.5},
        "size": {"type": "score", "score": 1.0},
        "way": {"type": "choice", "choice": "up"},
    });
    let check = |answer: Value| answers_to(&questions, answer.to_string().as_bytes());
    assert_eq!(check(json!({"answers": good})), Ok(good.clone()));
    for (path, wrong) in [
        ("/yes/noul", json!(2)),
        ("/size/score", json!(3)),
        ("/way/choice", json!("sideways")),
        ("/way/type", json!("noul")),
        ("/yes", Value::Null),
    ] {
        let mut answers = good.clone();
        *answers.pointer_mut(path).unwrap() = wrong;
        assert_eq!(
            check(json!({"answers": answers})),
            Err("The response of the decision API has a wrong format"),
            "{path}"
        );
    }
    assert_eq!(check(json!({"answers": []})), Err("The response of the decision API has no answers"));
    assert_eq!(
        check(json!({"prompt_feedback": {"block_reason": "SAFETY"}})),
        Err("The decision API refused the input")
    );
    assert_eq!(answers_to(&questions, b"{"), Err("The response of the decision API has a wrong format"));
}
