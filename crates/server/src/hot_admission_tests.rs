//! HotWriteGate: in-flight diagnostics, waiting admission and the draining response.
use crate::{Error, HotWriteGate};
use axum::response::IntoResponse;
use std::time::Duration;

#[tokio::test]
async fn blocked_close_lists_the_held_permits_at_most_five() {
    let gate = HotWriteGate::default();
    let held = gate.admit("POST attachments/upload s1".into()).await.unwrap();
    let mut more = Vec::new();
    for i in 0..6 {
        more.push(gate.admit(format!("rpc method{i}")).await.unwrap());
    }
    let closer = {
        let g = gate.clone();
        tokio::spawn(async move { g.close().await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!closer.is_finished(), "close must wait for in-flight permits");
    let report = gate.inflight_report(5);
    assert!(report.contains("POST attachments/upload s1 held"), "{report}");
    assert!(report.contains("(+2 more)"), "{report}");
    assert_eq!(report.matches("held").count(), 5, "{report}");
    drop(held);
    drop(more);
    tokio::time::timeout(Duration::from_secs(30), closer).await.unwrap().unwrap();
    assert_eq!(gate.inflight_report(5), "none");
}

#[tokio::test]
async fn request_arriving_while_closed_waits_for_reopen_without_blocking_close() {
    let gate = HotWriteGate::default();
    let before = gate.admit("rpc a".into()).await.unwrap();
    let closer = {
        let g = gate.clone();
        tokio::spawn(async move { g.close().await })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    let waiter = {
        let g = gate.clone();
        tokio::spawn(async move { g.admit("POST /x".into()).await.map(|_| ()) })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "must wait while closed");
    // The waiter holds no permit, so releasing the in-flight one lets close finish.
    drop(before);
    tokio::time::timeout(Duration::from_secs(30), closer).await.unwrap().unwrap();
    assert!(!waiter.is_finished());
    gate.reopen();
    tokio::time::timeout(Duration::from_secs(30), waiter).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn closed_past_the_bound_answers_503_with_retry_after() {
    let gate = HotWriteGate::default();
    gate.set_max_wait(Duration::from_millis(60));
    gate.close().await;
    let err = gate.admit("POST /x".into()).await.err().expect("must time out");
    assert_eq!(err.message, "HOT_DEPLOY_DRAINING");
    let response = err.into_response();
    assert_eq!(response.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(axum::http::header::RETRY_AFTER).is_some());
    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("HOT_DEPLOY_DRAINING"));
    assert_eq!(
        Error::rpc(-32006, "SESSION_BUSY").into_response().status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    gate.reopen();
    assert!(gate.admit("POST /x".into()).await.is_ok());
}
