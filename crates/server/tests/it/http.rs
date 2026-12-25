//! HTTP routes: turns, health, cookies and the files of the page.

use super::*;

#[tokio::test]
async fn http_turn_interrupt_requires_same_origin_cookie_csrf_and_send_scope() {
    let f = Fixture::new();
    let origin = "http://127.0.0.1:8787";
    let path = "/api/turn/interrupt";
    let (status, headers, _) = f
        .http(
            "POST",
            "/auth/pair/consume",
            Some(origin),
            None,
            None,
            json!({"code_or_token":f.token,"label":"stop-test","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let (_, _, session) = f.http("GET", "/auth/session", None, Some(cookie), None, Value::Null).await;
    let csrf = session["csrf_token"].as_str().unwrap();
    let params = json!({"session_id":"s-a","run_id":"run-1","command":{"id":"stop","created_at_ms":auth::now_ms()}});
    for (site, token) in [
        (None, Some(csrf)),
        (Some("http://wrong.example"), Some(csrf)),
        (Some(origin), None),
        (Some(origin), Some("wrong")),
    ] {
        assert_eq!(f.http("POST", path, site, Some(cookie), token, params.clone()).await.0, StatusCode::FORBIDDEN);
    }
    let (_, _, result) = f.http("POST", path, Some(origin), Some(cookie), Some(csrf), params).await;
    // This fixture has no runtime. A valid browser reached the shared route.
    assert_eq!(result["error"]["code"], -32007, "{result}");
}

#[tokio::test]
async fn http_boundary_health_and_csrf_cookie_logout_contract() {
    let f = Fixture::new();
    let (status, _, v) = f.http("GET", "/healthz", None, None, None, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["protocol_major"], 1);
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["backend_commit"], harness_server::backend_build_commit());
    assert_eq!(f.http("GET", "/healthz", Some("null"), None, None, Value::Null).await.0, StatusCode::FORBIDDEN);
    let origin = "http://127.0.0.1:8787";
    let (status, h, grant) = f
        .http(
            "POST",
            "/auth/pair/consume",
            Some(origin),
            None,
            None,
            json!({"code_or_token":f.token,"label":"browser","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(grant.get("token").is_none());
    let set = h["set-cookie"].to_str().unwrap();
    assert!(
        set.contains("HttpOnly")
            && set.contains("SameSite=Strict")
            && !set.contains("Domain=")
            && !set.contains("Secure")
    );
    let cookie = set.split(';').next().unwrap();
    let (status, _, session) = f.http("GET", "/auth/session", None, Some(cookie), None, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(session.get("token").is_none());
    assert_eq!(
        f.http("POST", "/auth/logout", Some(origin), Some(cookie), None, json!({})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http("POST", "/auth/logout", Some(origin), Some(cookie), Some("wrong"), json!({})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http("POST", "/auth/logout", None, Some(cookie), Some(session["csrf_token"].as_str().unwrap()), json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let csrf = session["csrf_token"].as_str();
    let (status, headers, _) = f.http("POST", "/auth/logout", Some(origin), Some(cookie), csrf, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let name = cookie.split('=').next().unwrap();
    assert_eq!(headers["set-cookie"], format!("{name}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"));
    assert_eq!(
        f.http("GET", "/auth/session", Some(origin), Some(cookie), None, Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn http_remote_cookie_secure_native_token_and_query_secret_rejection() {
    let f = Fixture::new();
    let (code, _) = f.code(vec![DeviceScope::Read], 300, auth::now_ms());
    let (_, h, v) = f
        .http(
            "POST",
            "/auth/pair/consume",
            Some("https://tunnel.example:443"),
            None,
            None,
            json!({"code_or_token":code,"label":"phone","client_kind":"web"}),
        )
        .await;
    assert!(h["set-cookie"].to_str().unwrap().contains("; Secure"));
    assert!(v.get("token").is_none());
    let (code, _) = f.code(vec![DeviceScope::Send], 300, auth::now_ms());
    let (status, _, v) = f
        .http(
            "POST",
            "/auth/pair/consume",
            None,
            None,
            None,
            json!({"code_or_token":code,"label":"native","client_kind":"native"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["token"].as_str().is_some());
    assert_eq!(
        f.http(
            "POST",
            "/auth/pair/consume",
            Some("https://tunnel.example:443"),
            None,
            None,
            json!({"code_or_token":f.token,"label":"remote","client_kind":"web"})
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(f.http("GET", "/rpc?token=secret", None, None, None, Value::Null).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn hashed_assets_are_cached_and_served_precompressed_when_accepted() {
    let f = Fixture::new();
    let dist = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dist.path().join("assets")).unwrap();
    std::fs::write(dist.path().join("index.html"), "page").unwrap();
    std::fs::write(dist.path().join("assets/app.js"), "plain").unwrap();
    std::fs::write(dist.path().join("assets/app.js.gz"), "packed").unwrap();
    let server = f.server.clone().with_web_dist(dist.path().to_path_buf());
    for (path, accept, body, encoding, cache) in [
        ("/assets/app.js", Some("br, gzip"), "packed", Some("gzip"), "immutable"),
        ("/assets/app.js", Some("gzip;q=0"), "plain", None, "immutable"),
        ("/assets/app.js", None, "plain", None, "immutable"),
        ("/assets/missing.js", Some("gzip"), "", None, "no-store"),
        ("/", Some("gzip"), "page", None, "no-store"),
    ] {
        let mut req = Request::builder().uri(path).header("host", "127.0.0.1:8787");
        if let Some(accept) = accept {
            req = req.header("accept-encoding", accept);
        }
        let res = server.clone().router().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.headers().get("content-encoding").map(|v| v.to_str().unwrap()), encoding, "{path} {accept:?}");
        assert!(res.headers()["cache-control"].to_str().unwrap().contains(cache), "{path}");
        let bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], body.as_bytes(), "{path} {accept:?}");
    }
}

#[tokio::test]
async fn http_bad_content_type_origin_kind_and_static_path_are_rejected() {
    let f = Fixture::new();
    let req = Request::builder()
        .method("POST")
        .uri("/auth/pair/consume")
        .header("host", "127.0.0.1:8787")
        .header("origin", "http://127.0.0.1:8787")
        .body(Body::from("{} "))
        .unwrap();
    assert_eq!(f.server.clone().router().oneshot(req).await.unwrap().status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    for (origin, kind) in [(None, "web"), (Some("http://127.0.0.1:8787"), "native")] {
        assert_eq!(
            f.http(
                "POST",
                "/auth/pair/consume",
                origin,
                None,
                None,
                json!({"code_or_token":f.token,"label":"x","client_kind":kind})
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(f.http("GET", "/../../auth.key", None, None, None, Value::Null).await.0, StatusCode::NOT_FOUND);
    let res = f
        .server
        .clone()
        .router()
        .oneshot(Request::builder().uri("/").header("host", "127.0.0.1:8787").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(res.headers()["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
}
