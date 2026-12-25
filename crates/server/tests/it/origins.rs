//! Which Host and Origin a request may come from.

use super::*;

#[test]
fn exact_origin_scheme_port_host_and_null_rejected() {
    let f = Fixture::new();
    for origin in [
        "http://evil.example:8787",
        "http://127.0.0.1:8788",
        "https://127.0.0.1:8787",
        "http://127.0.0.1",
        "http://127.0.0.1:8787/",
        "http://127.0.0.1.evil:8787",
        "null",
        "",
        "https://tunnel.example",
    ] {
        assert_eq!(err_code(f.server.allowlist.check(&f.headers(Some(origin), true))), -32002, "{origin}");
    }
    for origin in ["http://127.0.0.1:8787", "https://tunnel.example:443"] {
        assert!(f.server.allowlist.check(&f.headers(Some(origin), false)).is_ok());
    }
    for host in ["evil.example:8787", "127.0.0.1:8788", "127.0.0.1", "localhost:8787", "127.0.0.1:8787.evil"] {
        let mut h = f.headers(None, true);
        h.insert("host", host.parse().unwrap());
        assert_eq!(err_code(f.server.allowlist.check(&h)), -32002);
    }
    let mut h = f.headers(None, true);
    h.remove("host");
    assert!(f.server.allowlist.check(&h).is_err());
}

#[test]
fn duplicate_security_headers_fail_closed() {
    let f = Fixture::new();
    for key in ["host", "origin", "authorization"] {
        let mut h = f.headers(Some("http://127.0.0.1:8787"), true);
        let val = h.get(key).unwrap().clone();
        h.append(key, val);
        if key == "authorization" {
            assert!(f.server.auth.authenticate(&h, None, Ingress { lan: false }, 1000).is_err());
        } else {
            assert!(f.server.allowlist.check(&h).is_err());
        }
    }
    let mut h = f.headers(Some("http://127.0.0.1:8787"), false);
    h.insert("cookie", format!("{COOKIE_NAME}={}; {COOKIE_NAME}={}", f.token, f.token).parse().unwrap());
    assert!(f.server.auth.authenticate(&h, Some("http://127.0.0.1:8787"), Ingress { lan: false }, 1000).is_err());
}

#[test]
fn allowlist_configuration_rejects_remote_cleartext_and_url_paths() {
    for origin in [
        "http://tunnel.example:80",
        "https://good.example/",
        "https://good.example/path",
        "https://good.example?token=a",
        "https://user@good.example",
        "null",
    ] {
        assert!(Allowlist::new(vec!["good.example".into()], vec![origin.into()]).is_err(), "{origin}");
    }
    assert!(Allowlist::new(Vec::new(), vec![]).is_err());
    assert!(Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).is_ok());
}

#[test]
fn loopback_tunnel_and_forwarded_headers_never_replace_credentials() {
    let f = Fixture::new();
    for host in ["127.0.0.1:8787", "tunnel.example:443"] {
        let mut h = f.headers(None, false);
        h.insert("host", host.parse().unwrap());
        h.insert("x-forwarded-for", "127.0.0.1".parse().unwrap());
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(f.server.allowlist.check(&h).is_ok());
        assert_eq!(err_code(f.server.auth.authenticate(&h, None, Ingress { lan: false }, 1000)), -32001);
    }
    assert!(f.server.auth.authenticate(&f.headers(None, true), None, Ingress { lan: false }, 1000).is_ok());
    for token in ["", "abc", &"0".repeat(64), &"A".repeat(64)] {
        let mut h = f.headers(None, false);
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert_eq!(err_code(f.server.auth.authenticate(&h, None, Ingress { lan: false }, 1000)), -32001);
    }
}

#[test]
fn browser_never_accepts_bearer_and_native_never_accepts_cookie() {
    let f = Fixture::new();
    let origin = "http://127.0.0.1:8787";
    assert!(f
        .server
        .auth
        .authenticate(&f.headers(Some(origin), true), Some(origin), Ingress { lan: false }, 1000)
        .is_err());
    let mut h = f.headers(Some(origin), false);
    h.insert("cookie", format!("{COOKIE_NAME}={}", f.token).parse().unwrap());
    assert!(f.server.auth.authenticate(&h, Some(origin), Ingress { lan: false }, 1000).is_ok());
    assert!(f.server.auth.authenticate(&h, None, Ingress { lan: false }, 1000).is_err());
    h.insert("authorization", format!("Bearer {}", f.token).parse().unwrap());
    assert!(f.server.auth.authenticate(&h, Some(origin), Ingress { lan: false }, 1000).is_err());
}

#[tokio::test]
async fn http_wrong_origin_or_host_rejected_with_valid_cookie() {
    let f = Fixture::new();
    for (host, origin) in [
        ("evil.example:8787", "http://127.0.0.1:8787"),
        ("127.0.0.1:8787", "http://127.0.0.1:8788"),
        ("127.0.0.1:8787", "https://127.0.0.1:8787"),
        ("127.0.0.1", "http://127.0.0.1:8787"),
    ] {
        let req = Request::builder()
            .uri("/auth/session")
            .header("host", host)
            .header("origin", origin)
            .header("cookie", format!("{COOKIE_NAME}={}", f.token))
            .body(Body::empty())
            .unwrap();
        assert_eq!(f.server.clone().router().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn originless_session_get_requires_browser_same_origin_evidence_and_cookie_only() {
    let f = Fixture::new();
    let cookie = format!("{COOKIE_NAME}={}", f.token);
    let cases = [
        (Some("same-origin"), None, None, StatusCode::OK),
        (None, Some("http://127.0.0.1:8787/panel?x=1"), None, StatusCode::OK),
        (None, Some("https://tunnel.example:443/panel"), None, StatusCode::OK),
        (None, None, None, StatusCode::FORBIDDEN),
        (Some("cross-site"), None, None, StatusCode::FORBIDDEN),
        (Some("same-site"), None, None, StatusCode::FORBIDDEN),
        (Some("none"), None, None, StatusCode::FORBIDDEN),
        (Some("cross-site"), Some("http://127.0.0.1:8787/panel"), None, StatusCode::FORBIDDEN),
        (None, Some("http://127.0.0.1:8788/panel"), None, StatusCode::FORBIDDEN),
        (None, Some("https://127.0.0.1:8787/panel"), None, StatusCode::FORBIDDEN),
        (None, Some("http://127.0.0.1.evil:8787/panel"), None, StatusCode::FORBIDDEN),
        (None, Some("/panel"), None, StatusCode::FORBIDDEN),
        (Some("same-origin"), None, Some("null"), StatusCode::FORBIDDEN),
    ];
    for (site, referer, origin, status) in cases {
        let mut req =
            Request::builder().uri("/auth/session").header("host", "127.0.0.1:8787").header("cookie", &cookie);
        if let Some(site) = site {
            req = req.header("sec-fetch-site", site);
        }
        if let Some(r) = referer {
            req = req.header("referer", r);
        }
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let res = f.server.clone().router().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), status, "site={site:?}, referer={referer:?}, origin={origin:?}");
        if status == StatusCode::OK {
            let b = res.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&b).unwrap();
            assert!(v["csrf_token"].is_string());
            assert!(v.get("token").is_none());
        }
    }
    for (host, cookie, bearer, expected) in [
        ("bad.example", Some(cookie.as_str()), false, StatusCode::FORBIDDEN),
        ("127.0.0.1:8787", None, false, StatusCode::UNAUTHORIZED),
        ("127.0.0.1:8787", Some(cookie.as_str()), true, StatusCode::FORBIDDEN),
    ] {
        let mut req =
            Request::builder().uri("/auth/session").header("host", host).header("sec-fetch-site", "same-origin");
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        if bearer {
            req = req.header("authorization", format!("Bearer {}", f.token));
        }
        assert_eq!(
            f.server.clone().router().oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status(),
            expected
        );
    }
    let mut headers = f.headers(None, false);
    headers.insert("cookie", cookie.parse().unwrap());
    headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
    assert_eq!(err_code(f.server.auth.authenticate(&headers, None, Ingress { lan: false }, auth::now_ms())), -32001);
    let req = Request::builder()
        .uri("/auth/session")
        .header("host", "127.0.0.1:8787")
        .header("cookie", cookie)
        .header("sec-fetch-site", "same-origin")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(f.server.clone().router().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
}
