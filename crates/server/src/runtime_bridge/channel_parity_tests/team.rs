//! What the members of an Ultra team leave for a session.

use super::*;
use crate::runtime_bridge::test_support::{ask, seed_card};

/// A gateway of AGY that keeps the requests it gets and answers each with "ok".
async fn gateway(f: &Fixture) -> (Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = Arc::clone(&requests);
    let answers = axum::Router::new().fallback(move |body: axum::Json<Value>| {
        seen.lock().unwrap().push(body.0);
        let answer =
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]});
        async move { ([("content-type", "text/event-stream")], format!("data: {answer}\n\n")) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.service.registry.set_agy_gateway_url(format!("http://{}", listener.local_addr().unwrap()));
    (requests, tokio::spawn(async move { axum::serve(listener, answers).await.unwrap() }))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_behind_the_gateway_gets_the_news_of_its_team_once_and_remembers_them() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let (requests, server) = gateway(f).await;
    let sid = channels.open(AgyGateway, "team", true).await;
    seed_card(f, &sid);
    ask(f, &sid, "Which port does the service use?");
    for runs in [1, 2] {
        channels.turn(AgyGateway, &sid).await;
        f.runs_finish(&sid, runs).await;
    }
    let requests = requests.lock().unwrap();
    let news = requests.iter().map(|request| request.to_string().matches("Which port does the service use?").count());
    assert_eq!(news.collect::<Vec<_>>(), [1, 1]);
    let waiting = f.service.store.read_with(|db| harness_store::team::offer_window(db, &sid)).unwrap();
    assert!(waiting.is_none());
    server.abort();
    channels.gateway.abort();
}
