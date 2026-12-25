use super::test_support::{patient, Fixture};
use super::*;
use harness_providers::decision::{DecisionBackend, DecisionConfig, DecisionResult};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
/// The delay of a mock that takes the request and never answers it.
pub(super) const NEVER: u64 = u64::MAX;
/// Limits for a request that is meant to run into its limit. Each one is longer, until the request got far enough first.
pub(super) const GROWING_LIMITS: [Duration; 4] =
    [Duration::from_millis(250), Duration::from_secs(1), Duration::from_secs(4), Duration::from_secs(16)];
const PATIENT: [Duration; 1] = [Duration::from_secs(60)];
fn patient_backend() -> DecisionBackend {
    let backend = DecisionBackend::default();
    patient(&backend);
    backend
}
pub(super) async fn mock(
    code: u16,
    delay: u64,
    probability: f64,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Value>>, tokio::task::JoinHandle<()>) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Value::Null));
    let (c, s) = (count.clone(), seen.clone());
    let router = axum::Router::new().route(
        "/v1beta/decisions",
        axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let (c, s) = (c.clone(), s.clone());
            async move {
                assert_eq!(headers["x-goog-api-key"], "decision-fixture-not-a-secret");
                c.fetch_add(1, Ordering::SeqCst);
                *s.lock().unwrap() = body.clone();
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let mut answers = serde_json::Map::new();
                for (id, q) in body["questions"].as_object().unwrap() {
                    answers.insert(
                        id.clone(),
                        match q["type"].as_str().unwrap() {
                            "noul" => json!({"type":"noul","noul":probability}),
                            "choice" => json!({"type":"choice","choice":"med"}),
                            "score" => json!({"type":"score","score":if id=="file_1"{0.0}else{2.0}}),
                            _ => panic!("unexpected question"),
                        },
                    );
                }
                (axum::http::StatusCode::from_u16(code).unwrap(), axum::Json(json!({"answers":answers})))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (endpoint, count, seen, task)
}
#[tokio::test]
async fn early_stop_uses_shared_yes_no_with_all_exclusions_and_fails_closed() {
    let (endpoint, count, seen, task) = mock(200, 0, 0.91).await;
    let backend = patient_backend();
    let mut cfg = config(endpoint);
    cfg.prefetch_backend = "low".into();
    assert_eq!(cfg.early_stop_threshold, 0.9);
    let mut invalid = cfg.clone();
    invalid.early_stop_threshold = 0.84;
    assert!(!invalid.valid());
    invalid.early_stop_threshold = 0.95;
    assert!(invalid.valid());
    backend.configure(cfg.clone());
    assert!(matches!(
        backend.early_stop("s".into(), "fix and test", "next test; continue?").await,
        DecisionResult::Unavailable(_)
    ));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    cfg.early_stop = true;
    backend.configure(cfg);
    assert!(
        matches!(backend.early_stop("s".into(),"fix and test","next test; continue?").await,DecisionResult::Available(p) if p==0.91)
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let body = seen.lock().unwrap().clone();
    assert_eq!(body["questions"].as_object().unwrap().len(), 1);
    assert_eq!(body["questions"]["q"]["type"], "noul");
    let instructions = body["questions"]["q"]["instructions"].as_str().unwrap();
    for exclusion in
        ["credentials/passwords", "product choice", "requested plan", "cancellation", "If unsure answer no"]
    {
        assert!(instructions.contains(exclusion));
    }
    assert!(body["input"].as_str().unwrap().contains("terminal_assistant_text"));
    task.abort();
    let (endpoint, _, _, task) = mock(503, 0, 0.99).await;
    backend.configure(DecisionConfig { early_stop: true, ..config(endpoint) });
    assert!(matches!(backend.early_stop("s".into(), "work", "remaining").await, DecisionResult::Unavailable(_)));
    task.abort();
    backend.configure(DecisionConfig {
        early_stop: true,
        api_key_env: "HARNESS_EARLY_STOP_ABSENT_TEST_KEY".into(),
        ..Default::default()
    });
    assert!(matches!(backend.early_stop("s".into(), "work", "remaining").await, DecisionResult::Unavailable(_)));
}

pub(super) fn config(endpoint: String) -> DecisionConfig {
    let name = "HARNESS_DECISION_FIXTURE_KEY";
    std::env::set_var(name, "decision-fixture-not-a-secret");
    DecisionConfig { endpoint, api_key_env: name.into(), prefetch_backend: "gemini".into(), ..Default::default() }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_backend_yes_no_choice_score_and_single_batched_turn() {
    let (url, hits, seen, task) = mock(200, 0, 0.9).await;
    let backend = patient_backend();
    backend.configure(config(url));
    assert_eq!(backend.yes_no("read source.rs".into(), "Need source?".into()).await, DecisionResult::Available(0.9));
    assert_eq!(
        backend
            .choice(
                "task".into(),
                "Choose tier".into(),
                [("low".into(), "simple".into()), ("med".into(), "complex".into())].into()
            )
            .await,
        DecisionResult::Available("med".into())
    );
    assert_eq!(
        backend.score("task".into(), [("f".into(), "Relevance".into())].into()).await,
        DecisionResult::Available([("f".into(), 1.0)].into())
    );
    let before = hits.load(Ordering::SeqCst);
    let result = backend
        .decide_turn(
            "sid".into(),
            "read source".into(),
            [("file_0".into(), "source.rs".into())].into(),
            [("anchor_0".into(), "ledger".into())].into(),
        )
        .await;
    let DecisionResult::Available(result) = result else {
        panic!("expected available");
    };
    assert_eq!(hits.load(Ordering::SeqCst) - before, 1);
    assert_eq!(result.prefetch_probability, 0.9);
    assert_eq!(result.file_scores["file_0"], 1.0);
    assert!(result.tier.is_none());
    assert!(result.notes.is_none());
    let body = seen.lock().unwrap().clone();
    assert_eq!(body["model"], "gemini-decision-1");
    assert_eq!(body["questions"].as_object().unwrap().len(), 3);
    task.abort();
    let _ = task.await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_attempt_persistence_does_not_expire_a_received_decision_body() {
    let mut rounds = Vec::new();
    for limit in GROWING_LIMITS {
        let (url, hits, _, task) = mock(200, 0, 0.9).await;
        let backend = patient_backend();
        backend.set_request_limit(limit);
        backend.configure(config(url));
        let audits = Arc::new(Mutex::new(Vec::new()));
        let sink = audits.clone();
        backend.set_audit_sink(Arc::new(move |audit| {
            if audit.phase == "attempt" {
                // A synchronous commit to the database that takes longer than the whole request may.
                std::thread::sleep(limit + Duration::from_millis(150));
            }
            sink.lock().unwrap().push(audit);
        }));
        let result = backend.yes_no("inspect".into(), "need files?".into()).await;
        task.abort();
        let _ = task.await;
        let audits = std::mem::take(&mut *audits.lock().unwrap());
        rounds.push(format!("{limit:?}: {result:?}"));
        if result == DecisionResult::Available(0.9) {
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert_eq!(audits.iter().map(|a| a.phase).collect::<Vec<_>>(), ["attempt", "completed"]);
            assert_eq!(audits[0].result["http_status"], 200);
            assert!(!audits[1].fallback);
            return;
        }
    }
    panic!("the commit used up the time of the request: {rounds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decision_body_errors_keep_one_sanitized_http_attempt_and_one_completion() {
    use axum::{body::Body, http::StatusCode, routing::post};
    use futures_util::{stream, StreamExt};
    const PRIVATE_BODY: &str = "synthetic-private-body";
    for (status, partial, expected) in [
        (StatusCode::FORBIDDEN, false, "403"),
        (StatusCode::OK, false, "The response of the decision API has a wrong format"),
        (StatusCode::OK, true, "The call timed out"),
    ] {
        let app = axum::Router::new().route(
            "/v1beta/decisions",
            post(move |_: axum::Json<Value>| async move {
                let body = if partial {
                    // Send headers and a first chunk, then hold the remaining body.
                    let first = stream::iter([Ok::<_, std::convert::Infallible>(PRIVATE_BODY)]);
                    Body::from_stream(first.chain(stream::pending()))
                } else {
                    Body::from(PRIVATE_BODY)
                };
                (status, body)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = patient_backend();
        backend.configure(config(url));
        let audits = Arc::new(Mutex::new(Vec::new()));
        let sink = audits.clone();
        backend.set_audit_sink(Arc::new(move |audit| sink.lock().unwrap().push(audit)));
        let mut result = DecisionResult::Unavailable("not asked".into());
        let limits = if partial { &GROWING_LIMITS[..] } else { &PATIENT[..] };
        for limit in limits {
            audits.lock().unwrap().clear();
            backend.set_request_limit(*limit);
            result = backend.yes_no("inspect".into(), "need files?".into()).await;
            // The body can only be cut short once the headers have come.
            if audits.lock().unwrap()[0].result["http_status"].is_u64() {
                break;
            }
        }
        task.abort();
        let _ = task.await;
        assert!(matches!(result, DecisionResult::Unavailable(ref reason) if reason.contains(expected)), "{result:?}");
        let audits = audits.lock().unwrap();
        assert_eq!(audits.iter().map(|a| a.phase).collect::<Vec<_>>(), ["attempt", "completed"]);
        assert_eq!(audits[0].result["http_status"], status.as_u16());
        assert!(audits[1].fallback);
        assert!(!serde_json::to_string(&*audits).unwrap().contains(PRIVATE_BODY));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_missing_key_auth_failure_timeout_and_safe_audit() {
    let backend = patient_backend();
    backend
        .configure(DecisionConfig { api_key_env: "HARNESS_DECISION_MISSING_KEY_UNSET".into(), ..Default::default() });
    assert!(
        matches!(backend.yes_no("hello".into(),"need?".into()).await,DecisionResult::Unavailable(reason) if reason.contains("is not set up"))
    );
    for (code, delay, reason) in [(401, 0, "401"), (403, 0, "403"), (200, NEVER, "timed out")] {
        let (url, hits, _, task) = mock(code, delay, 0.9).await;
        backend.configure(config(url));
        let audits = Arc::new(Mutex::new(Vec::new()));
        let sink = audits.clone();
        backend.set_audit_sink(Arc::new(move |a| sink.lock().unwrap().push(a)));
        let limits = if delay == NEVER { &GROWING_LIMITS[..] } else { &PATIENT[..] };
        for limit in limits {
            audits.lock().unwrap().clear();
            backend.set_request_limit(*limit);
            let result = backend.yes_no("read file".into(), "need?".into()).await;
            assert!(matches!(result, DecisionResult::Unavailable(ref r) if r.contains(reason)), "{result:?}");
            if hits.load(Ordering::SeqCst) > 0 {
                break;
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let audits = audits.lock().unwrap().clone();
        assert_eq!(audits.iter().filter(|a| a.phase == "completed").count(), 1);
        assert!(audits.last().unwrap().fallback);
        assert!(!serde_json::to_string(&audits[0]).unwrap().contains("decision-fixture-not-a-secret"));
        assert!(backend.public_state()["reason"].as_str().unwrap().contains(reason));
        task.abort();
        let _ = task.await;
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn decision_warm_rpc_never_touches_the_generation_endpoint() {
    let f = Fixture::new();
    let allowlist = auth::Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist).unwrap().with_runtime(f.service.clone());
    // 后端默认关闭时预热是空操作，但 RPC 仍立即成功 / A disabled backend is a no-op, yet the RPC still answers at once.
    assert_eq!(crate::rpc::dispatch(&server, &f.admin, "decision.warm", json!({})).await.unwrap(), json!({"ok":true}));
    // 启用 Gemini 后端后仍立即返回，且预热不打生成端点（不消耗模型额度）。
    // Enabled, the reply stays immediate and warm-up never calls the generation endpoint (no model quota).
    let (endpoint, hits, _, task) = mock(200, 0, 0.9).await;
    f.service.registry.configure_decision(config(endpoint));
    assert_eq!(crate::rpc::dispatch(&server, &f.admin, "decision.warm", json!({})).await.unwrap(), json!({"ok":true}));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "warm-up must not hit the decision generation endpoint");
    assert!(matches!(
        f.service.registry.decision.yes_no("read file".into(), "need?".into()).await,
        DecisionResult::Available(_)
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "real decisions still work unchanged");
    task.abort();
    let _ = task.await;
}
fn negative_prefetch_outcome(f: &Fixture, sid: &str) {
    observe_event(
        &f.service.dispatcher,
        sid,
        "prefetch.outcome",
        None,
        json!({"schema_version":2,"counts":{"covered":0,"redundant":0,"miss":1}}),
        None,
        auth::now_ms(),
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_on_invalid_json_is_memory_only() {
    let f = Fixture::new();
    let sid = f.create();
    let path = f._dir.path().join("config.json");
    f.service.registry.configure_catalog(path.clone(), vec![]);
    for invalid in [br#"{"providers":[{"id":"custom"}"#.as_slice(), br#"{"decision_api":null}"#.as_slice()] {
        std::fs::write(&path, invalid).unwrap();
        f.service.registry.configure_decision(DecisionConfig {
            prefetch_backend: "gemini".into(),
            prefetch_auto_off_window: 1,
            ..Default::default()
        });
        negative_prefetch_outcome(&f, &sid);
        assert!(f.service.registry.check_prefetch_auto_off(&sid, None).is_some());
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
        assert_eq!(f.service.registry.decision.stored_config().prefetch_backend, "low");
        assert_eq!(f.events(&sid, "prefetch.auto_off").last().unwrap()["persisted"], false);
    }
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_does_not_persist_effective_model_prices() {
    use harness_providers::prefetch_cost::TokenPrices;
    let f = Fixture::new();
    let sid = f.create();
    let path = f._dir.path().join("config.json");
    let mut cfg =
        DecisionConfig { prefetch_backend: "gemini".into(), prefetch_auto_off_window: 1, ..Default::default() };
    cfg.prefetch_prices.insert("fixture/manual".into(), TokenPrices::from_io(1.0, 2.0));
    let disk = json!({"schema_version":20,"providers":[{"id":"custom"}],"decision_api":cfg});
    std::fs::write(&path, disk.to_string()).unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![]);
    f.service.registry.configure_decision(cfg.clone());
    let decision = &f.service.registry.decision;
    decision.set_model_price_source(Arc::new(|| [("fixture/dynamic".into(), TokenPrices::from_io(3.0, 4.0))].into()));
    assert!(decision.config().prefetch_prices.contains_key("fixture/dynamic"));
    negative_prefetch_outcome(&f, &sid);
    assert!(f.service.registry.check_prefetch_auto_off(&sid, None).is_some());
    assert_eq!(f.events(&sid, "prefetch.auto_off")[0]["persisted"], true);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["providers"], disk["providers"]);
    assert_eq!(saved["decision_api"]["prefetch_backend"], "low");
    assert_eq!(saved["decision_api"]["prefetch_prices"], disk["decision_api"]["prefetch_prices"]);
    assert_eq!(decision.stored_config().prefetch_prices, cfg.prefetch_prices);
    decision.set_model_price_source(Arc::new(Default::default));
    assert_eq!(decision.config().prefetch_prices, cfg.prefetch_prices);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_persist_key_reference_require_manage_and_do_not_echo_plaintext() {
    let f = Fixture::new();
    let path = f._dir.path().join("config.json");
    std::fs::write(&path, r#"{"schema_version":20,"custom":"keep"}"#).unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![]);
    let mut guest = f.admin.clone();
    guest.scopes = vec![harness_types::DeviceScope::Read];
    assert!(f.service.registry.decision_set(&guest, json!({"config":{"prefetch_backend":"gemini"}})).is_err());
    let state=f.service.registry.decision_set(&f.admin,json!({"config":{"prefetch_backend":"gemini","api_key_env":"HARNESS_DECISION_MISSING_KEY_UNSET","prefetch_threshold":0.7,"early_stop":true,"early_stop_threshold":0.95,"early_stop_timeout_ms":7000}})).unwrap();
    assert_eq!(state["configured"], false);
    assert!(state["reason"].as_str().unwrap().contains("is not set up"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["decision_api"]["early_stop_threshold"], 0.95);
    assert_eq!(state["early_stop_timeout_ms"], 7000);
    assert_eq!(saved["decision_api"]["early_stop"], true);
    assert_eq!(state["early_stop"], true);
    assert_eq!(saved["custom"], "keep");
    assert_eq!(saved["decision_api"]["prefetch_threshold"], 0.7);
    assert!(path.with_extension("json.bak-decision-settings").exists());
    let restart = DecisionBackend::default();
    restart.configure(serde_json::from_value(saved["decision_api"].clone()).unwrap());
    assert_eq!(restart.public_state()["prefetch_backend"], "gemini");
    #[cfg(windows)]
    {
        let plaintext = "local-fixture-key-for-encryption-test";
        let state = f.service.registry.decision_set(&f.admin, json!({"config":{},"api_key":plaintext})).unwrap();
        assert_eq!(state["configured"], true);
        assert!(!state.to_string().contains(plaintext));
        assert!(!std::fs::read_to_string(&path).unwrap().contains(plaintext));
    }
    let state = f.service.registry.decision_set(&f.admin, json!({"config":{"prefetch_backend":"low"}})).unwrap();
    assert_eq!(state["prefetch_backend"], "low");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_rotation_daily_minute_all_exhausted_and_restart_state() {
    use harness_providers::decision::next_pacific_midnight_ms;
    for kind in ["PerDay", "PerMinute", "all"] {
        let f = Fixture::new();
        let count = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (c, bodies) = (count.clone(), captured.clone());
        let router=axum::Router::new().route("/v1beta/decisions",axum::routing::post(move|headers:axum::http::HeaderMap,axum::Json(body):axum::Json<Value>|{
            let (c,bodies)=(c.clone(),bodies.clone());async move {
                c.fetch_add(1,Ordering::SeqCst);bodies.lock().unwrap().push(body);
                let first=headers["x-goog-api-key"]=="fixture-rotation-first-1111";
                if first || kind=="all" {
                    let quota=if kind=="PerMinute"{"GenerateRequestsPerMinute"}else{"GenerateRequestsPerDay"};
                    (axum::http::StatusCode::TOO_MANY_REQUESTS,axum::Json(json!({"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":quota}]},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"120s"}]}})))
                } else {(axum::http::StatusCode::OK,axum::Json(json!({"answers":{"q":{"type":"noul","noul":0.8}}})))}
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let prefix = format!("HARNESS_ROTATION_{kind}");
        std::env::set_var(&prefix, "fixture-rotation-first-1111");
        std::env::set_var(format!("{prefix}_2"), "fixture-rotation-second-2222");
        let cfg = DecisionConfig { api_key_env: prefix, endpoint, ..Default::default() };
        f.service.registry.configure_decision(cfg.clone());
        let result = f.service.registry.decision.yes_no("read file".into(), "need?".into()).await;
        if kind == "all" {
            assert!(matches!(result,DecisionResult::Unavailable(r) if r.contains("All keys")));
        } else {
            assert_eq!(result, DecisionResult::Available(0.8));
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
        let bodies = captured.lock().unwrap().clone();
        assert_eq!(bodies[0], bodies[1], "rotation must retry the identical batch");
        let state = f.service.registry.decision_get();
        let keys = state["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0]["suffix"], "1111");
        if kind == "PerMinute" {
            assert_eq!(keys[0]["status"], "cooling down");
            assert!(keys[0]["cooldown_until_ms"].as_i64().unwrap() > auth::now_ms() + 110000);
        } else {
            assert_eq!(keys[0]["status"], "used up for today");
            assert_eq!(keys[0]["exhausted_until_ms"], next_pacific_midnight_ms(auth::now_ms()));
        }
        let raw = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row("SELECT value_json FROM meta WHERE key='decision_key_state'", [], |r| {
                    r.get::<_, String>(0)
                })?)
            })
            .unwrap();
        assert!(!raw.contains("fixture-rotation"));
        let restarted = ProviderRegistry::new(f.service.dispatcher.clone());
        restarted.configure_decision(cfg);
        restarted.set_store(f.service.store.clone());
        assert_eq!(restarted.decision_get()["keys"], state["keys"]);
        let events = f.events("global", "decision.completed");
        assert!(events.iter().any(|e| e["key_index"] == 2 && e["rotated"] == true));
        assert!(!serde_json::to_string(&events).unwrap().contains("fixture-rotation"));
        if kind == "all" {
            let again = restarted.decision.yes_no("read".into(), "need?".into()).await;
            assert!(matches!(again, DecisionResult::Unavailable(_)));
            assert_eq!(count.load(Ordering::SeqCst), 2);
        }
        task.abort();
        let _ = task.await;
    }
}
