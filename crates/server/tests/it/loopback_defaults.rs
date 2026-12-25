//! 回环别名与错误协商回归 / Loopback aliases and rejection negotiation regressions.
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use harness_server::{auth::Allowlist, Server};
use harness_store::{Store, StoreConfig};
use http_body_util::BodyExt;
use tower::ServiceExt;

#[tokio::test]
async fn loopback_aliases_are_exact_and_browser_rejections_are_html_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    Allowlist::add_loopback(8787, &mut hosts, &mut origins);
    let server =
        Server::new(Store::open(StoreConfig::new(dir.path())).unwrap(), Allowlist::new(hosts, origins).unwrap())
            .unwrap();
    for host in ["127.0.0.1:8787", "localhost:8787", "[::1]:8787"] {
        let res = server
            .clone()
            .router()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("host", host)
                    .header("origin", format!("http://{host}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{host}");
    }
    for (path, accept, content) in [
        ("/", "text/html", "text/html"),
        ("/", "application/json", "application/json"),
        ("/rpc", "text/html", "application/json"),
        ("/auth/session", "text/html", "application/json"),
    ] {
        let res = server
            .clone()
            .router()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("host", "localhost.evil:8787")
                    .header("accept", accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(res.headers()["content-type"].to_str().unwrap().starts_with(content));
        let body = res.into_body().collect().await.unwrap().to_bytes();
        if content == "text/html" {
            assert!(String::from_utf8_lossy(&body).contains("Access denied"));
        } else {
            assert!(serde_json::from_slice::<serde_json::Value>(&body).unwrap().get("error").is_some());
        }
    }
    for (host, origin) in [
        ("localhost:8788", "http://localhost:8787"),
        ("localhost:8787", "http://localhost:8788"),
        ("192.168.1.6:8787", "http://192.168.1.6:8787"),
        ("localhost:8787", "http://localhost.evil:8787"),
    ] {
        let res = server
            .clone()
            .router_lan()
            .oneshot(
                Request::builder().uri("/").header("host", host).header("origin", origin).body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
}
