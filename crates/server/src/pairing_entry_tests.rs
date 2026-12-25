//! 已绑定入口回归测试 / Bound-entry regression tests.
use super::*;

fn fixture() -> (tempfile::TempDir, Server) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = harness_store::StoreConfig::new(dir.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(config).unwrap();
    let allowlist = Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap();
    let server = Server::new(store, allowlist).unwrap();
    *server.lan_entries.write().unwrap() = vec![LanEntry::default(); 2];
    (dir, server)
}

#[tokio::test]
async fn first_unavailable_second_bound_pair_link_uses_second() {
    let (_dir, server) = fixture();
    // 占用端口确保首项绑定失败，不依赖本机网卡 / Reserve a port for deterministic bind failure without relying on NICs.
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert!(tokio::net::TcpListener::bind(occupied.local_addr().unwrap()).await.is_err());
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    server.register_lan_listener(1, &second).unwrap();
    let info = server.phone_pair_info("ABCD-EFGH", 123);
    assert_eq!(info["phone_entry_ready"], true);
    assert_eq!(info["pair_url"], format!("http://{}/#p=ABCDEFGH", second.local_addr().unwrap()));
    // 较早配置的入口稍后上线时恢复优先级 / An earlier configured entry takes priority when it later binds.
    server.register_lan_listener(0, &occupied).unwrap();
    assert_eq!(
        server.phone_pair_info("ABCD-EFGH", 123)["lan_url"],
        format!("http://{}", occupied.local_addr().unwrap())
    );
}

#[tokio::test]
async fn both_unavailable_pair_entry_is_explicitly_not_ready() {
    let (_dir, server) = fixture();
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    for listener in [&first, &second] {
        assert!(tokio::net::TcpListener::bind(listener.local_addr().unwrap()).await.is_err());
    }
    let info = server.phone_pair_info("ABCD-EFGH", 123);
    assert_eq!(info["phone_entry_ready"], false);
    assert!(info["pair_url"].is_null());
    assert!(info["lan_url"].is_null());
}

#[tokio::test]
async fn a_port_in_use_is_named_but_a_network_that_is_not_up_yet_is_not() {
    let (_dir, server) = fixture();
    let addr = "192.168.1.6:8787".parse().unwrap();
    let reason = || server.phone_pair_info("ABCD-EFGH", 123)["phone_entry_reason"].as_str().unwrap().to_owned();
    server.report_lan_problem(0, addr, &std::io::ErrorKind::AddrNotAvailable.into());
    assert!(!reason().contains("192.168.1.6"), "{}", reason());
    server.report_lan_problem(1, addr, &std::io::ErrorKind::AddrInUse.into());
    assert!(reason().contains("192.168.1.6:8787") && reason().contains("in use"), "{}", reason());
    // The other address works, or this one does later.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    server.register_lan_listener(1, &listener).unwrap();
    assert!(!reason().contains("192.168.1.6"), "{}", reason());
}

#[tokio::test]
async fn loopback_browser_login_requires_the_origin_and_host_of_the_listener_and_a_post() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (_dir, mut server) = fixture();
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    Allowlist::add_loopback(8787, &mut hosts, &mut origins);
    server.allowlist = Allowlist::new(hosts, origins).unwrap();
    server.auth.bootstrap(&auth::random_secret().unwrap(), auth::now_ms()).unwrap();
    for (lan, method, origin, host, ok) in [
        (false, "POST", Some("http://127.0.0.1:8787"), "127.0.0.1:8787", true),
        (false, "POST", Some("http://localhost:8787"), "localhost:8787", true),
        (false, "POST", Some("http://[::1]:8787"), "[::1]:8787", true),
        (true, "POST", Some("http://127.0.0.1:8787"), "127.0.0.1:8787", false),
        (false, "POST", Some("http://127.0.0.1:18803"), "127.0.0.1:8787", false),
        (false, "POST", None, "127.0.0.1:8787", false),
        (false, "GET", Some("http://127.0.0.1:8787"), "127.0.0.1:8787", false),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri("/auth/local/browser")
            .header("host", host)
            .header("x-forwarded-for", "127.0.0.1")
            .header("x-forwarded-host", "127.0.0.1:8787");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let router = if lan { server.clone().router_lan() } else { server.clone().router() };
        let response = router.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status().is_success(), ok, "{lan} {method} {origin:?} {host}");
        assert_eq!(response.headers().contains_key("set-cookie"), ok);
    }
}

#[tokio::test]
async fn browser_cookie_names_isolate_two_ports_even_in_the_same_store() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (_dir, server) = fixture();
    server.auth.bootstrap(&auth::random_secret().unwrap(), auth::now_ms()).unwrap();
    let mut cookies = Vec::new();
    for port in [18801, 18803] {
        let mut instance = server.clone();
        let mut hosts = Vec::new();
        let mut origins = Vec::new();
        Allowlist::add_loopback(port, &mut hosts, &mut origins);
        instance.allowlist = Allowlist::new(hosts, origins).unwrap();
        let response = instance
            .clone()
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/auth/local/browser")
                    .header("host", format!("127.0.0.1:{port}"))
                    .header("origin", format!("http://127.0.0.1:{port}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success());
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.starts_with(&format!("harness_session_{port}=")));
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        cookies.push(cookie.split(';').next().unwrap().to_owned());
        let browser = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap())
            .find(|v| v.starts_with(&format!("harness_browser_{port}=")))
            .unwrap();
        assert!(browser.contains("HttpOnly; SameSite=Strict"));
        cookies.push(browser.split(';').next().unwrap().to_owned());
    }
    let jar = cookies.join("; ");
    for port in [18801, 18803] {
        let mut instance = server.clone();
        let mut h = Vec::new();
        let mut o = Vec::new();
        Allowlist::add_loopback(port, &mut h, &mut o);
        instance.allowlist = Allowlist::new(h, o).unwrap();
        let response = instance
            .router()
            .oneshot(
                Request::builder()
                    .uri("/auth/session")
                    .header("host", format!("127.0.0.1:{port}"))
                    .header("origin", format!("http://127.0.0.1:{port}"))
                    .header("cookie", &jar)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "each port must retain its own login");
    }
}

// 内存 Router 请求，不连接运行中的服务 / In-memory requests, never a live service.
async fn browser_login(server: &Server, path: &str, cookie: Option<&str>, body: Value, lan: bool) -> Response {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", "127.0.0.1:8787")
        .header("origin", "http://127.0.0.1:8787")
        .header("content-type", "application/json");
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    let router = if lan { server.clone().router_lan() } else { server.clone().router() };
    router.oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap()
}

async fn browser_grant(response: Response) -> (Value, String, String) {
    assert_eq!(response.status(), StatusCode::OK);
    let cookies: Vec<_> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| {
            let value = v.to_str().unwrap();
            assert!(value.contains("HttpOnly; SameSite=Strict"));
            value.split(';').next().unwrap().to_owned()
        })
        .collect();
    let session = cookies.iter().find(|v| v.starts_with("harness_session_8787=")).unwrap().clone();
    let browser = cookies.iter().find(|v| v.starts_with("harness_browser_8787=")).unwrap().clone();
    assert_ne!(session.split_once('=').unwrap().1, browser.split_once('=').unwrap().1);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (serde_json::from_slice(&body).unwrap(), session, browser)
}

#[tokio::test]
async fn local_browser_reuses_persisted_identity_rotates_credentials_and_preserves_history() {
    let (_dir, mut server) = fixture();
    let at = auth::now_ms();
    let master = auth::random_secret().unwrap();
    server.auth.bootstrap(&master, at).unwrap();
    let (legacy, legacy_token) =
        server.auth.consume(&master, "Local browser", "web", PairSource::LocalPage, at).unwrap();
    let (first, mut session, mut browser) =
        browser_grant(browser_login(&server, "/auth/local/browser", None, json!({}), false).await).await;
    for _ in 0..26 {
        let old_token = session.split_once('=').unwrap().1.to_owned();
        let device = server.auth.by_token(&old_token, at).unwrap();
        let mut closed = server.auth.watch(&device);
        let jar = format!("{session}; {browser}");
        let (grant, next_session, next_browser) =
            browser_grant(browser_login(&server, "/auth/local/browser", Some(&jar), json!({}), false).await).await;
        assert_eq!(grant["device_id"], first["device_id"]);
        assert_eq!(browser, next_browser);
        assert_ne!(session, next_session);
        assert!(server.auth.by_token(&old_token, at).is_err());
        assert!(server.auth.current(&device, at).is_err());
        assert!(*closed.borrow_and_update(), "old connections are notified");
        session = next_session;
        browser = next_browser;
    }
    server.auth = Auth::new(server.auth.store.clone());
    // 无会话 Cookie 仍可凭持久标识复用，但仅限本机登录入口 / Identifier reuse is restricted to local login.
    let (grant, _, _) =
        browser_grant(browser_login(&server, "/auth/local/browser", Some(&browser), json!({}), false).await).await;
    assert_eq!(grant["device_id"], first["device_id"]);
    assert_eq!(server.auth.by_token(&legacy_token, at).unwrap().id, legacy.device_id);
    let count: i64 =
        server.auth.store.read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM device", [], |r| r.get(0))?)).unwrap();
    assert_eq!(count, 3, "root, untouched history and one browser");
    let link = server.auth.issue_local_login(auth::now_ms()).unwrap();
    let (grant, _, _) = browser_grant(
        browser_login(&server, "/auth/local/consume", Some(&browser), json!({"token":link}), false).await,
    )
    .await;
    assert_eq!(grant["device_id"], first["device_id"]);
}

#[tokio::test]
async fn local_browser_identity_never_restores_revoked_or_expired_devices_or_bypasses_ingress() {
    let (_dir, server) = fixture();
    let at = auth::now_ms();
    server.auth.bootstrap(&auth::random_secret().unwrap(), at).unwrap();
    let (grant, session, browser) =
        browser_grant(browser_login(&server, "/auth/local/browser", None, json!({}), false).await).await;
    let id = grant["device_id"].as_str().unwrap();
    assert!(!browser_login(&server, "/auth/local/browser", Some(&browser), json!({}), true)
        .await
        .status()
        .is_success());
    assert!(server.auth.by_token(browser.split_once('=').unwrap().1, at).is_err());
    let (other, _, _) =
        browser_grant(browser_login(&server, "/auth/local/browser", None, json!({}), false).await).await;
    assert_ne!(grant["device_id"], other["device_id"]);
    server.auth.revoke_session(id, at).unwrap();
    let jar = format!("{session}; {browser}");
    let (replacement, _, new_browser) =
        browser_grant(browser_login(&server, "/auth/local/browser", Some(&jar), json!({}), false).await).await;
    assert_ne!(replacement["device_id"], grant["device_id"]);
    assert_ne!(new_browser, browser);
    assert!(server.auth.by_token(session.split_once('=').unwrap().1, at).is_err());
    let revoked: Option<i64> = server
        .auth
        .store
        .read_with(|c| Ok(c.query_row("SELECT revoked_at_ms FROM device WHERE id=?1", [id], |r| r.get(0))?))
        .unwrap();
    assert_eq!(revoked, Some(at));
    let replacement_id = replacement["device_id"].as_str().unwrap().to_owned();
    server
        .auth
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE device SET expires_at_ms=?2 WHERE id=?1", (&replacement_id, at))?;
            Ok(())
        })
        .unwrap();
    let (fresh, _, _) =
        browser_grant(browser_login(&server, "/auth/local/browser", Some(&new_browser), json!({}), false).await).await;
    assert_ne!(fresh["device_id"], replacement["device_id"]);
    let duplicate = format!("{new_browser}; {new_browser}");
    assert!(!browser_login(&server, "/auth/local/browser", Some(&duplicate), json!({}), false)
        .await
        .status()
        .is_success());
}
#[tokio::test]
async fn local_cli_login_reuses_device_rotates_token_and_rejects_lan_and_cross_site() {
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let (_dir, server) = fixture();
    server.auth.bootstrap(&auth::random_secret().unwrap(), auth::now_ms()).unwrap();
    async fn request(server: &Server, lan: bool, origin: Option<&str>, site: Option<&str>) -> Response {
        let mut request = Request::post("/auth/local/cli").header("Host", "127.0.0.1:8787");
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        if let Some(site) = site {
            request = request.header("Sec-Fetch-Site", site);
        }
        let router = if lan { server.clone().router_lan() } else { server.clone().router() };
        router.oneshot(request.body(axum::body::Body::empty()).unwrap()).await.unwrap()
    }
    let response = request(&server, false, None, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let old = first["token"].as_str().unwrap();
    let device = server.auth.by_token(old, auth::now_ms()).unwrap();
    assert_eq!(device.label, "CLI");
    let mut watcher = server.auth.watch(&device);
    let response = request(&server, false, Some("http://127.0.0.1:8787"), Some("same-origin")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(first["device_id"], second["device_id"]);
    assert_ne!(first["token"], second["token"]);
    assert!(server.auth.by_token(old, auth::now_ms()).is_err());
    assert!(server.auth.by_token(second["token"].as_str().unwrap(), auth::now_ms()).is_ok());
    assert!(*watcher.borrow_and_update());
    let count: u64 = server
        .auth
        .store
        .read_with(|c| Ok(c.query_row("SELECT count(*) FROM device WHERE label='CLI'", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(count, 1);
    for (lan, origin, site) in [
        (true, None, None),
        (true, Some("http://127.0.0.1:8787"), None),
        (false, Some("https://evil.example"), None),
        (false, None, Some("cross-site")),
    ] {
        assert!(!request(&server, lan, origin, site).await.status().is_success());
    }
    // A revoked identity is not resurrected; the next local login establishes one new active identity.
    server.auth.revoke(&server.auth.local_admin().unwrap(), device.id.as_str(), auth::now_ms(), None).unwrap();
    let (replacement, _) = server.auth.login_local_cli(auth::now_ms()).unwrap();
    assert_ne!(replacement.device_id, device.id);
}
