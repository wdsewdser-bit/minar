use std::sync::Arc;

use axum::{body::Body, http::{Request, StatusCode}};
use harness_providers::{
    claude_bridge::CLAUDE_BRIDGE_DEPS_MISSING_HINT, ClaudeBridge, ClaudeBridgeConfig,
};
use harness_server::{
    auth::Allowlist,
    runtime_bridge::{ProviderRegistry, RuntimeService},
    Server,
};
use harness_store::{Store, StoreConfig};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

async fn query_healthz(bridge_dir: &std::path::Path) -> (StatusCode, Value) {
    let temp_store = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(temp_store.path())).unwrap();
    let allowlist = Allowlist::new(vec!["127.0.0.1".into()], vec![]).unwrap();
    let server = Server::new(store.clone(), allowlist).unwrap();

    let registry = Arc::new(ProviderRegistry::new(server.dispatcher.clone()));
    let script_path = bridge_dir.join("main.mjs");
    std::fs::write(&script_path, "// test stub
").unwrap();
    let claude = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script_path),
        ..ClaudeBridgeConfig::default()
    }));
    registry.set_claude_bridge(claude);

    let runtime = Arc::new(
        RuntimeService::new(store, server.dispatcher.clone(), registry, Vec::new()).unwrap(),
    );
    let app = server.with_runtime(runtime).router();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    (status, json)
}

#[tokio::test]
async fn healthz_exposes_warning_when_claude_bridge_node_modules_missing() {
    let bridge_dir = tempfile::tempdir().unwrap();
    let (status, body) = query_healthz(bridge_dir.path()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    let warnings = body["warnings"].as_array().expect("warnings array present");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str() == Some(CLAUDE_BRIDGE_DEPS_MISSING_HINT)),
        "expected missing deps hint in warnings: {body}"
    );
}

#[tokio::test]
async fn healthz_has_no_warning_when_claude_bridge_node_modules_present() {
    let bridge_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(bridge_dir.path().join("node_modules")).unwrap();
    let (status, body) = query_healthz(bridge_dir.path()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert!(
        body.get("warnings").is_none(),
        "expected no warnings when node_modules exists: {body}"
    );
}
