use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use harness_server::{auth::Allowlist, Server};
use harness_store::{Store, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{fs, path::Path};
use tower::ServiceExt;

async fn get(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (parts.status, parts.headers, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn health(router: &Router) -> Value {
    let (status, headers, body) = get(router, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store");
    serde_json::from_str(&body).unwrap()
}

fn stage(dist: &Path, version: &str, html: &str) {
    fs::create_dir_all(dist).unwrap();
    fs::write(dist.join("index.html"), html).unwrap();
    fs::write(dist.join("build-info.json"), json!({"web_commit": version}).to_string()).unwrap();
}

#[tokio::test]
async fn web_only_switch_updates_health_and_keeps_old_chunks_until_full_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = StoreConfig::new(tmp.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let base = tmp.path().join("release/web/dist");
    let initial = "a".repeat(40);
    let first_overlay = "b".repeat(40);
    let next_overlay = "c".repeat(40);
    stage(&base, &initial, "base index");
    fs::create_dir(base.join("assets")).unwrap();
    fs::write(base.join("assets/main-initial.js"), "base chunk").unwrap();

    let server = Server::new(
        Store::open(config).unwrap(),
        Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap(),
    )
    .unwrap()
    .with_web_dist(base.clone());
    let ordinary = health(&server.clone().router()).await;
    assert_eq!(ordinary["frontend_commit"], initial);
    assert!(ordinary.get("frontend_overlay_id").is_none());
    let managed = server.clone().with_web_overlay(tmp.path(), 8787).unwrap();
    let router = managed.clone().router();
    let lan = managed.router_lan();
    let before = health(&router).await;
    assert_eq!(before["frontend_commit"], initial);
    let id = before["frontend_overlay_id"].as_str().unwrap();
    let root = tmp.path().join("web-only/8787").join(id);
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::write(root.join("assets/main-first.js"), "first overlay chunk").unwrap();
    stage(&root.join("builds").join(&first_overlay), &first_overlay, "first overlay index");
    assert_eq!(get(&router, "/").await.2, "base index", "staging is not publication");

    fs::write(root.join("current"), &first_overlay).unwrap();
    let after = health(&router).await;
    assert_eq!(after["frontend_overlay_id"], id);
    assert_eq!(after["backend_commit"], before["backend_commit"]);
    assert_eq!(after["frontend_commit"], first_overlay);
    let (status, headers, body) = get(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(body, "first overlay index");
    assert_eq!(get(&router, "/index.html").await.2, "first overlay index");
    assert_eq!(get(&lan, "/").await.2, "first overlay index");
    assert_eq!(health(&lan).await["frontend_commit"], first_overlay);
    let (_, headers, chunk) = get(&router, "/assets/main-first.js").await;
    assert_eq!(chunk, "first overlay chunk");
    assert!(headers["cache-control"].to_str().unwrap().contains("immutable"));
    assert_eq!(get(&router, "/assets/main-initial.js").await.2, "base chunk");

    stage(&root.join("builds").join(&next_overlay), &next_overlay, "next overlay index");
    fs::write(root.join("current"), &next_overlay).unwrap();
    assert_eq!(health(&router).await["frontend_commit"], next_overlay);
    assert_eq!(get(&router, "/assets/main-first.js").await.2, "first overlay chunk");
    assert_eq!(get(&router, "/current").await.0, StatusCode::NOT_FOUND);

    // Full restart or rollback to the very same release path gets a fresh
    // identity. It must never reuse the overlay from the prior brain.
    let relaunched = server.with_web_overlay(tmp.path(), 8787).unwrap().router();
    let reloaded = health(&relaunched).await;
    assert_ne!(reloaded["frontend_overlay_id"], id);
    assert_eq!(reloaded["frontend_commit"], initial);
    assert_eq!(get(&relaunched, "/").await.2, "base index");
    assert_eq!(get(&relaunched, "/assets/main-first.js").await.0, StatusCode::NOT_FOUND);
    assert_eq!(fs::read_to_string(base.join("index.html")).unwrap(), "base index");
}
