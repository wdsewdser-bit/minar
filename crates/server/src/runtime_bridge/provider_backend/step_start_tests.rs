//! What the start of a step owes the database: everything is saved, in order, and no worker thread waits for it.

use super::super::{
    backend_streams::tests::{poll_with_a_busy_writer, SlowCommit},
    w11_review_tests::{
        agy_init_line, agy_result_line, command, create_agy_session, install_agy, register_mcp, user_message, AgyMock,
        Fixture,
    },
};
use super::*;

fn request(sid: &str, run: &str, provider: &str, model: &str) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new(sid),
        run_id: RunId::new(run),
        step_id: StepId::new(format!("{run}-step")),
        provider_id: ProviderId::new(provider),
        model_id: model.into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new(format!("{provider}:api")),
        system_layers: vec!["system".into()],
        messages: vec![user_message("hello")],
        tools_schema: json!({"tools": []}),
        max_output_tokens: 256,
    }
}

fn step(f: &Fixture, request: PreparedRequest) -> ModelStream {
    use futures_util::TryStreamExt;
    let started = f.service.registry.run_step(request, CancellationToken::new());
    Box::pin(futures_util::stream::once(started).try_flatten())
}

async fn all_events(stream: ModelStream) -> Vec<ModelEvent> {
    stream.map(|event| event.unwrap()).collect().await
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_api_step_never_holds_the_worker_for_the_database() {
    let f = Fixture::new();
    let sid = f.create();
    let stream = step(&f, request(&sid, "run", "test", "one"));
    poll_with_a_busy_writer(&f, all_events(stream), || {
        let sent = !f.model.started_requests.lock().unwrap().is_empty();
        assert!(!sent || f.events(&sid, "run.started").len() == 1, "the request left before the run was recorded");
    })
    .await;
    assert_eq!(f.model.started_requests.lock().unwrap().len(), 1);
    assert_eq!(f.events(&sid, "run.started")[0]["model"], "one");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_native_agy_step_never_holds_the_worker_for_the_database() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    mock.push(vec![agy_init_line("conversation"), agy_result_line("conversation", "ok")], Duration::ZERO);
    install_agy(&f.service.registry, mock);
    let sid = create_agy_session(&f).await;
    register_mcp(&f.service.registry, &sid);
    let stream = step(&f, request(&sid, "run", "agy", "gemini-4-hydrogen-low"));
    poll_with_a_busy_writer(&f, all_events(stream), || ()).await;
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    assert_eq!(f.events(&sid, "provider.warning")[0]["code"], "AGY_STARTING");
    let route = f.service.store.read_with(|c| harness_store::meta::get(c, &agy_route_key(&sid))).unwrap();
    assert_eq!(route, Some("agy_native".to_owned()));
}

/// The first step after a change of the gateway address builds the gateway: it knows the account pool too.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_step_asks_for_the_account_in_use() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    install_agy(registry, Arc::new(AgyMock::new()));
    let sid = create_agy_session(&f).await;
    let gateway_on = json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}});
    f.service.features_set(&f.admin, command("gateway-on", gateway_on)).await.unwrap();
    crate::usage::tests::write_agy_accounts(registry.agy_accounts.accounts_root(), &["used", "spare"]);

    let accounts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&accounts);
    let gateway = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let account = headers.get("x-harness-agy-account").map(|slot| slot.to_str().unwrap().to_owned());
        seen.lock().unwrap().push(account);
        let answer =
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]});
        async move { ([("content-type", "text/event-stream")], format!("data: {answer}\n\n")) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    registry.set_agy_gateway_url(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });

    all_events(step(&f, request(&sid, "run", "agy", "gemini-4-hydrogen-low"))).await;
    assert_eq!(*accounts.lock().unwrap(), [Some("slot-used".to_owned())]);
    server.abort();
    let _ = std::fs::remove_dir_all(registry.agy_accounts.accounts_root());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_step_writes_nothing_after_the_end_of_its_run() {
    let f = Fixture::new();
    let sid = f.create();
    let slow = SlowCommit::start(&f);
    let mut cancelled = step(&f, request(&sid, "run", "test", "one"));
    assert!(futures_util::poll!(cancelled.next()).is_pending());
    drop(cancelled);
    let (dispatcher, stream) = (f.service.dispatcher.clone(), sid.clone());
    let end = tokio::task::spawn_blocking(move || {
        let finished = json!({"run_id": "run", "status": "cancelled", "reason": "cancelled"});
        append_internal_event(&dispatcher, &stream, "run.finished", Some("run"), finished, None, auth::now_ms())
    });
    slow.finish();
    end.await.unwrap().unwrap();
    let (kinds, state): (String, String) = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT (SELECT group_concat(type) FROM (SELECT type FROM event WHERE stream_id=?1 AND run_id='run' ORDER BY seq)),
                        (SELECT state FROM session WHERE id=?1)",
                [&sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((kinds.as_str(), state.as_str()), ("run.started,run.finished", "idle"));
    assert!(f.model.started_requests.lock().unwrap().is_empty());
}
