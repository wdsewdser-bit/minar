//! 已绑定入口回归测试 / Bound-entry regression tests.
use super::*;

fn fixture() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = harness_store::StoreConfig::new(dir.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(config).unwrap();
    let allowlist = Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap();
    let server = Server::new(store, allowlist).unwrap();
    *server.lan_entries.write().unwrap() = vec![None, None];
    (server, dir)
}

#[tokio::test]
async fn first_unavailable_second_bound_pair_link_uses_second() {
    let (server, _dir) = fixture();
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
    assert_eq!(server.phone_pair_info("ABCD-EFGH", 123)["lan_url"], format!("http://{}", occupied.local_addr().unwrap()));
}

#[tokio::test]
async fn both_unavailable_pair_entry_is_explicitly_not_ready() {
    let (server, _dir) = fixture();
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
async fn r2_loopback_browser_login_requires_listener_origin_host_and_post() {
    use axum::{body::Body,http::Request};
    use tower::ServiceExt;
    let (mut server,_dir)=fixture();
    let mut hosts=Vec::new(); let mut origins=Vec::new();
    Allowlist::add_loopback(8787,&mut hosts,&mut origins);
    server.allowlist=Allowlist::new(hosts,origins).unwrap();
    server.auth.bootstrap(&auth::random_secret().unwrap(),auth::now_ms()).unwrap();
    for (lan,method,origin,host,ok) in [
        (false,"POST",Some("http://127.0.0.1:8787"),"127.0.0.1:8787",true),
        (false,"POST",Some("http://localhost:8787"),"localhost:8787",true),
        (false,"POST",Some("http://[::1]:8787"),"[::1]:8787",true),
        (true,"POST",Some("http://127.0.0.1:8787"),"127.0.0.1:8787",false),
        (false,"POST",Some("http://127.0.0.1:18803"),"127.0.0.1:8787",false),
        (false,"POST",None,"127.0.0.1:8787",false),
        (false,"GET",Some("http://127.0.0.1:8787"),"127.0.0.1:8787",false),
    ] {
        let mut request=Request::builder().method(method).uri("/auth/local/browser").header("host",host)
            .header("x-forwarded-for","127.0.0.1").header("x-forwarded-host","127.0.0.1:8787");
        if let Some(origin)=origin {request=request.header("origin",origin);}
        let router=if lan {server.clone().router_lan()}else{server.clone().router()};
        let response=router.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status().is_success(),ok,"{lan} {method} {origin:?} {host}");
        assert_eq!(response.headers().contains_key("set-cookie"),ok);
    }
}

#[tokio::test]
async fn r2_browser_cookie_names_isolate_two_ports_even_in_same_store() {
    use axum::{body::Body,http::Request};
    use tower::ServiceExt;
    let (server,_dir)=fixture();
    server.auth.bootstrap(&auth::random_secret().unwrap(),auth::now_ms()).unwrap();
    let mut cookies=Vec::new();
    for port in [18801,18803] {
        let mut instance=server.clone();
        let mut hosts=Vec::new();let mut origins=Vec::new();
        Allowlist::add_loopback(port,&mut hosts,&mut origins);
        instance.allowlist=Allowlist::new(hosts,origins).unwrap();
        let response=instance.clone().router().oneshot(Request::builder().method("POST").uri("/auth/local/browser")
            .header("host",format!("127.0.0.1:{port}")).header("origin",format!("http://127.0.0.1:{port}"))
            .body(Body::empty()).unwrap()).await.unwrap();
        assert!(response.status().is_success());
        let cookie=response.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.starts_with(&format!("harness_session_{port}=")));
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        cookies.push(cookie.split(';').next().unwrap().to_owned());
    }
    let jar=cookies.join("; ");
    for port in [18801,18803] {
        let mut instance=server.clone();let mut h=Vec::new();let mut o=Vec::new();
        Allowlist::add_loopback(port,&mut h,&mut o);instance.allowlist=Allowlist::new(h,o).unwrap();
        let response=instance.router().oneshot(Request::builder().uri("/auth/session")
            .header("host",format!("127.0.0.1:{port}")).header("origin",format!("http://127.0.0.1:{port}"))
            .header("cookie",&jar).body(Body::empty()).unwrap()).await.unwrap();
        assert!(response.status().is_success(),"each port must retain its own login");
    }
}
