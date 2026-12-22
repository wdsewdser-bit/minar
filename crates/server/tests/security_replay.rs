//! 安全、边界及补发黄金契约 / Security, negative boundaries and replay golden contracts.
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use harness_server::{
    auth::{self, Allowlist, Device, COOKIE_NAME, TOKEN_DOMAIN},
    replay::{Cursor, LiveBlock, Subscribe},
    rpc::{CLOSE_PROTOCOL, CLOSE_RESET, CLOSE_UNAUTHENTICATED},
    Ingress, Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::DeviceScope;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Barrier},
    time::Duration,
};
use tempfile::TempDir;
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use tower::ServiceExt;

struct Fixture {
    server: Server,
    token: String,
    admin: Device,
    _dir: TempDir,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path().join("data"));
        config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(config).unwrap();
        let token = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
        let server = Server::new(
            store,
            Allowlist::new(
                vec!["127.0.0.1:8787".into(), "tunnel.example:443".into()],
                vec![
                    "http://127.0.0.1:8787".into(),
                    "https://tunnel.example:443".into(),
                ],
            )
            .unwrap(),
        )
        .unwrap();
        server.auth.bootstrap(&token, 1000).unwrap();
        let admin = server.auth.by_token(&token, 1000).unwrap();
        Self {
            server,
            token,
            admin,
            _dir: dir,
        }
    }
    fn headers(&self, origin: Option<&str>, bearer: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("host", "127.0.0.1:8787".parse().unwrap());
        if let Some(o) = origin {
            h.insert("origin", o.parse().unwrap());
        }
        if bearer {
            h.insert(
                "authorization",
                format!("Bearer {}", self.token).parse().unwrap(),
            );
        }
        h
    }
    fn code(&self, scopes: Vec<DeviceScope>, ttl: i64, at: i64) -> (String, i64) {
        self.server
            .auth
            .create_pair(&self.admin, scopes, ttl, at)
            .unwrap()
    }
    fn child(&self, scopes: Vec<DeviceScope>) -> (Device, String) {
        let (code, _) = self.code(scopes, 300, 1000);
        let (_, token) = self
            .server
            .auth
            .consume(&code, "child", "native", false, 1000)
            .unwrap();
        (self.server.auth.by_token(&token, 1000).unwrap(), token)
    }
    fn append(&self, stream: &str, kind: &str, data: Value) -> u64 {
        append(&self.server.auth.store, stream, kind, data)
    }
    fn request(&self, mode: &str, cursor: Option<Cursor>) -> Subscribe {
        Subscribe {
            session_ids: vec!["s-a".into()],
            include_global: true,
            mode: mode.into(),
            cursor,
        }
    }
    fn cursor(&self, key: &str, gseq: u64) -> Cursor {
        Cursor {
            subscription_key: key.into(),
            log_epoch: self.server.dispatcher.log_epoch.clone(),
            gseq: gseq.to_string(),
        }
    }
    async fn http(
        &self,
        method: &str,
        path: &str,
        origin: Option<&str>,
        cookie: Option<&str>,
        csrf: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8787")
            .header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        } else if method == "GET" && path == "/auth/session" {
            req = req.header("sec-fetch-site", "same-origin");
        }
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        if let Some(c) = csrf {
            req = req.header("x-harness-csrf", c);
        }
        let res = self
            .server
            .clone()
            .router()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }
}
fn append(store: &Store, stream: &str, kind: &str, data: Value) -> u64 {
    let stream = stream.to_owned();
    let kind = kind.to_owned();
    let id = auth::random_secret().unwrap();
    store.write_with(move |tx,_| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,?2)",(&stream,if stream=="global" {"global"}else{"session"}))?;
        tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1",[&stream])?;
        let seq:i64=tx.query_row("SELECT last_seq FROM stream WHERE id=?1",[&stream],|r|r.get(0))?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,?2,?3,?4,1,1000,?5)",(id,stream,seq,kind,data.to_string()))?;Ok(tx.last_insert_rowid() as u64)
    }).unwrap()
}
fn live(f: &Fixture, rev: &str, text: &str) {
    f.server
        .dispatcher
        .set_live(LiveBlock { reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: rev.into(),
            text: text.into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .unwrap();
}
fn event_gseq(messages: &[Value]) -> Vec<u64> {
    messages
        .iter()
        .filter(|m| m["method"] == "event")
        .map(|m| m["params"]["gseq"].as_str().unwrap().parse().unwrap())
        .collect()
}
fn err_code<T>(r: harness_server::Result<T>) -> i32 {
    match r {
        Ok(_) => panic!("expected deterministic rejection"),
        Err(e) => e.code,
    }
}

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
        assert_eq!(
            err_code(f.server.allowlist.check(&f.headers(Some(origin), true))),
            -32002,
            "{origin}"
        );
    }
    for origin in ["http://127.0.0.1:8787", "https://tunnel.example:443"] {
        assert!(f
            .server
            .allowlist
            .check(&f.headers(Some(origin), false))
            .is_ok());
    }
    for host in [
        "evil.example:8787",
        "127.0.0.1:8788",
        "127.0.0.1",
        "localhost:8787",
        "127.0.0.1:8787.evil",
    ] {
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
    h.insert(
        "cookie",
        format!("{COOKIE_NAME}={}; {COOKIE_NAME}={}", f.token, f.token)
            .parse()
            .unwrap(),
    );
    assert!(f
        .server
        .auth
        .authenticate(&h, Some("http://127.0.0.1:8787"), Ingress { lan: false }, 1000)
        .is_err());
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
        assert!(
            Allowlist::new(vec!["good.example".into()], vec![origin.into()]).is_err(),
            "{origin}"
        );
    }
    assert!(Allowlist::new(Vec::new(), vec![]).is_err());
    assert!(Allowlist::new(
        vec!["127.0.0.1:8787".into()],
        vec!["http://127.0.0.1:8787".into()]
    )
    .is_ok());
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
    assert!(f
        .server
        .auth
        .authenticate(&f.headers(None, true), None, Ingress { lan: false }, 1000)
        .is_ok());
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
    h.insert(
        "cookie",
        format!("{COOKIE_NAME}={}", f.token).parse().unwrap(),
    );
    assert!(f.server.auth.authenticate(&h, Some(origin), Ingress { lan: false }, 1000).is_ok());
    assert!(f.server.auth.authenticate(&h, None, Ingress { lan: false }, 1000).is_err());
    h.insert(
        "authorization",
        format!("Bearer {}", f.token).parse().unwrap(),
    );
    assert!(f.server.auth.authenticate(&h, Some(origin), Ingress { lan: false }, 1000).is_err());
}
#[test]
fn pairing_one_shot_and_exact_expiration_boundary() {
    let f = Fixture::new();
    let (code, expires) = f.code(vec![DeviceScope::Read], 1, 1000);
    assert_eq!(expires, 2000);
    let (grant, token) = f
        .server
        .auth
        .consume(&code, "reader", "native", false, 1999)
        .unwrap();
    assert_eq!(grant.scopes, vec![DeviceScope::Read]);
    assert!(grant.token.is_none());
    assert!(f.server.auth.by_token(&token, 1999).is_ok());
    assert_eq!(
        err_code(f.server.auth.consume(&code, "again", "native", false, 1999)),
        -32001
    );
    let (code, _) = f.code(vec![DeviceScope::Read], 1, 1000);
    assert_eq!(
        err_code(
            f.server
                .auth
                .consume(&code, "expired", "native", false, 2000)
        ),
        -32001
    );
    assert_eq!(
        err_code(
            f.server
                .auth
                .consume(&code, "expired", "native", false, 2001)
        ),
        -32001
    );
}
#[test]
fn pairing_concurrent_consumers_only_one_commits() {
    let f = Fixture::new();
    let (code, _) = f.code(vec![DeviceScope::Send], 300, 1000);
    let barrier = Arc::new(Barrier::new(17));
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let auth = f.server.auth.clone();
            let code = code.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                auth.consume(&code, "racer", "native", false, 1001).is_ok()
            })
        })
        .collect();
    barrier.wait();
    assert_eq!(
        handles
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum::<usize>(),
        1
    );
    let count: i64 = f
        .server
        .auth
        .store
        .read_with(|c| Ok(c.query_row("SELECT count(*) FROM device", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(count, 2);
}
#[test]
fn pairing_negative_inputs_scope_attenuation_and_revoked_creator() {
    let f = Fixture::new();
    for ttl in [0, -1, 301, i64::MAX] {
        assert_eq!(
            err_code(
                f.server
                    .auth
                    .create_pair(&f.admin, vec![DeviceScope::Read], ttl, 1000)
            ),
            -32602
        );
    }
    assert!(f
        .server
        .auth
        .create_pair(&f.admin, vec![], 300, 1000)
        .is_err());
    let (sender, _) = f.child(vec![DeviceScope::Send]);
    assert!(sender.require(DeviceScope::Exec).is_err());
    assert_eq!(
        err_code(
            f.server
                .auth
                .create_pair(&sender, vec![DeviceScope::Read], 300, 1000)
        ),
        -32002
    );
    let (code, _) = f.code(vec![DeviceScope::Read], 300, 1000);
    for (label, kind) in [("", "native"), ("label", "evil")] {
        assert!(f
            .server
            .auth
            .consume(&code, label, kind, false, 1000)
            .is_err());
    }
    let (manager, _) = f.child(vec![DeviceScope::Manage, DeviceScope::Read]);
    assert!(f
        .server
        .auth
        .create_pair(&manager, vec![DeviceScope::Exec], 300, 1000)
        .is_err());
    let (orphan, _) = f
        .server
        .auth
        .create_pair(&manager, vec![DeviceScope::Read], 300, 1000)
        .unwrap();
    f.server.auth.revoke(&f.admin, &manager.id, 1001).unwrap();
    assert!(f
        .server
        .auth
        .consume(&orphan, "orphan", "native", false, 1002)
        .is_err());
    assert!(f
        .server
        .auth
        .consume(&f.token, "remote master", "web", false, 1000)
        .is_err());
    assert!(f
        .server
        .auth
        .consume(&f.token, "local master", "web", true, 1000)
        .is_ok());
}
#[test]
fn only_domain_separated_hashes_are_stored() {
    let f = Fixture::new();
    let (code, _) = f.code(vec![DeviceScope::Read], 300, 1000);
    let (grant, token) = f
        .server
        .auth
        .consume(&code, "reader", "native", false, 1000)
        .unwrap();
    let hashes: Vec<String> = f
        .server
        .auth
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT token_hash FROM device ORDER BY id")?;
            let rows = q.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert!(hashes.contains(&auth::digest(TOKEN_DOMAIN, &token)));
    assert!(hashes.contains(&auth::digest(TOKEN_DOMAIN, &f.token)));
    assert!(!hashes.contains(&blake3::hash(token.as_bytes()).to_hex().to_string()));
    let serialized = serde_json::to_string(&grant).unwrap();
    assert!(!serialized.contains(&token));
    assert!(hashes
        .iter()
        .all(|h| h != &token && h != &f.token && h.len() == 64));
    f.server.auth.store.flush().unwrap();
    for file in ["database.sqlite", "database.sqlite-wal"] {
        let path = f.server.auth.store.root_dir().join(file);
        if let Ok(bytes) = std::fs::read(path) {
            for secret in [&token, &f.token, &code] {
                assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
            }
        }
    }
}
#[test]
fn revocation_expiry_and_authorization_revision_boundaries() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let mut watcher = f.server.auth.watch(&child);
    assert!(!*watcher.borrow());
    let id = child.id.clone();
    f.server
        .auth
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE device SET expires_at_ms=2000 WHERE id=?1", [id])?;
            Ok(())
        })
        .unwrap();
    assert!(f.server.auth.by_token(&token, 1999).is_ok());
    assert_eq!(err_code(f.server.auth.by_token(&token, 2000)), -32001);
    f.server.auth.revoke(&f.admin, &child.id, 1500).unwrap();
    assert!(*watcher.borrow_and_update());
    assert!(f.server.auth.by_token(&token, 1500).is_err());
    assert!(f.server.auth.current(&child, 1500).is_err());
    assert!(f.server.auth.revoke(&child, &f.admin.id, 1500).is_err());
    assert_eq!(
        err_code(f.server.auth.revoke(&f.admin, "missing", 1500)),
        -32004
    );
}
#[test]
fn auth_key_is_random_stable_strict_and_test_local() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("only-test");
    let key = auth::load_or_create_key(&p).unwrap();
    assert_eq!(key.len(), 64);
    assert_eq!(key, auth::load_or_create_key(&p).unwrap());
    assert_ne!(key, auth::random_secret().unwrap());
    assert_eq!(std::fs::read_to_string(p.join("auth.key")).unwrap(), key);
    let other = dir.path().join("invalid");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("auth.key"), "invalid").unwrap();
    assert!(auth::load_or_create_key(&other).is_err());
    assert_eq!(
        std::fs::read_to_string(other.join("auth.key")).unwrap(),
        "invalid"
    );
}
#[cfg(windows)]
#[test]
fn windows_key_acl_has_one_protected_read_only_grant() {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            GetAce, GetSecurityDescriptorControl, ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION,
            SE_DACL_PROTECTED,
        },
        Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE},
    };
    let dir = tempfile::tempdir().unwrap();
    auth::load_or_create_key(&dir.path().join("auth")).unwrap();
    let wide: Vec<u16> = dir
        .path()
        .join("auth/auth.key")
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    unsafe {
        let mut sd = ptr::null_mut();
        let mut acl = ptr::null_mut();
        assert_eq!(
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut acl,
                ptr::null_mut(),
                &mut sd
            ),
            0
        );
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(
            GetSecurityDescriptorControl(sd, &mut control, &mut revision),
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        assert_eq!((*acl).AceCount, 1);
        let mut ace = ptr::null_mut();
        assert_ne!(GetAce(acl, 0, &mut ace), 0);
        let mask = (*(ace.cast::<ACCESS_ALLOWED_ACE>())).Mask;
        assert_eq!(mask & FILE_GENERIC_READ, FILE_GENERIC_READ);
        assert_eq!(mask & (FILE_GENERIC_WRITE & !FILE_GENERIC_READ), 0);
        assert_eq!(mask & DELETE, 0);
        LocalFree(sd);
    }
}

#[tokio::test]
async fn http_turn_interrupt_requires_same_origin_cookie_csrf_and_send_scope() {
    let f = Fixture::new();
    let origin = "http://127.0.0.1:8787";
    let path = "/api/turn/interrupt";
    let (status, headers, _) = f.http("POST", "/auth/pair/consume", Some(origin), None, None,
        json!({"code_or_token":f.token,"label":"stop-test","client_kind":"web"})).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let (_, _, session) = f.http("GET", "/auth/session", None, Some(cookie), None, Value::Null).await;
    let csrf = session["csrf_token"].as_str().unwrap();
    let params = json!({"session_id":"s-a","run_id":"run-1","command":{"id":"stop","created_at_ms":auth::now_ms()}});
    for (site, token) in [(None, Some(csrf)), (Some("http://wrong.example"), Some(csrf)), (Some(origin), None), (Some(origin), Some("wrong"))] {
        assert_eq!(f.http("POST", path, site, Some(cookie), token, params.clone()).await.0, StatusCode::FORBIDDEN);
    }
    let (_, _, result) = f.http("POST", path, Some(origin), Some(cookie), Some(csrf), params).await;
    // This fixture has no runtime. A valid browser reached the shared route.
    assert_eq!(result["error"]["code"], -32007, "{result}");
}

#[tokio::test]
async fn http_boundary_health_and_csrf_cookie_logout_contract() {
    let f = Fixture::new();
    let (status, _, v) = f
        .http("GET", "/healthz", None, None, None, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["ok"],true);assert_eq!(v["protocol_major"],1);assert_eq!(v["backend_commit"],harness_server::backend_build_commit());
    assert_eq!(
        f.http("GET", "/healthz", Some("null"), None, None, Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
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
    let (status, _, session) = f
        .http(
            "GET",
            "/auth/session",
            None,
            Some(cookie),
            None,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(session.get("token").is_none());
    assert_eq!(
        f.http(
            "POST",
            "/auth/logout",
            Some(origin),
            Some(cookie),
            None,
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http(
            "POST",
            "/auth/logout",
            Some(origin),
            Some(cookie),
            Some("wrong"),
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http(
            "POST",
            "/auth/logout",
            None,
            Some(cookie),
            Some(session["csrf_token"].as_str().unwrap()),
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.http(
            "POST",
            "/auth/logout",
            Some(origin),
            Some(cookie),
            session["csrf_token"].as_str(),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.http(
            "GET",
            "/auth/session",
            Some(origin),
            Some(cookie),
            None,
            Value::Null
        )
        .await
        .0,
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
    assert_eq!(
        f.http("GET", "/rpc?token=secret", None, None, None, Value::Null)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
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
    assert_eq!(
        f.server
            .clone()
            .router()
            .oneshot(req)
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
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
    assert_eq!(
        f.http("GET", "/../../auth.key", None, None, None, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let res = f
        .server
        .clone()
        .router()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("script-src 'self'"));
}

#[test]
fn live_deltas_bound_long_stream_bytes_and_reconstruct_every_revision() {
    use harness_types::events::LiveBlockDelta;

    let f = Fixture::new();
    let begin = |enabled| {
        f.server
            .dispatcher
            .begin_with_live_deltas(&f.admin, f.request("baseline", None), enabled)
            .unwrap()
            .subscription
    };
    let mut legacy = begin(false);
    let mut compact = begin(true);
    let mut current = LiveBlock {
        session_id: "s-a".into(),
        message_id: "long".into(),
        rev: "1".into(),
        text: "开始".into(),
        reasoning: "思考".into(),
        thinking_tokens: None,
        updated_at_ms: None,
    };
    f.server.dispatcher.set_live(current.clone()).unwrap();
    let poll = |sub: &mut harness_server::replay::Subscription| {
        let batch = f.server.dispatcher.poll(sub).unwrap();
        assert_eq!(batch.len(), 1, "{batch:?}");
        batch.into_iter().next().unwrap()
    };
    let first = poll(&mut compact);
    assert_eq!(first["method"], "stream.snapshot");
    let mut reconstructed: LiveBlock = serde_json::from_value(first["params"].clone()).unwrap();
    let mut compact_bytes = first.to_string().len();
    let mut snapshot_bytes = poll(&mut legacy).to_string().len();
    for rev in 2..=2144 {
        current.rev = rev.to_string();
        if rev % 4 == 0 {
            current.text.push_str("结果🙂\n");
        } else {
            current.reasoning.push_str("reasoning with a quoted \"string\" and Unicode 思考\n");
        }
        f.server.dispatcher.set_live(current.clone()).unwrap();
        let snapshot = poll(&mut legacy);
        assert_eq!(snapshot["method"], "stream.snapshot");
        let delta = poll(&mut compact);
        assert_eq!(delta["method"], "stream.delta");
        assert_eq!(delta["params"].get("text").is_some(), rev % 4 == 0);
        assert_eq!(delta["params"].get("reasoning").is_some(), rev % 4 != 0);
        compact_bytes += delta.to_string().len();
        snapshot_bytes += snapshot.to_string().len();
        let delta: LiveBlockDelta = serde_json::from_value(delta["params"].clone()).unwrap();
        assert!(reconstructed.apply_delta(delta));
        assert_eq!(reconstructed, serde_json::from_value::<LiveBlock>(snapshot["params"].clone()).unwrap());
    }
    assert_eq!(reconstructed, current);
    println!("live wire bytes (2144 revisions): snapshot={snapshot_bytes}, delta={compact_bytes}");
    assert!(compact_bytes < 2144 * 256);
    assert!(compact_bytes * 10 < snapshot_bytes);
}

#[test]
fn baseline_barrier_captures_all_live_revisions_and_acceptance_first() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "hello");
    let baseline = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    assert_eq!(baseline.acceptance["cut_gseq"], "1");
    assert_eq!(baseline.notifications[0]["method"], "subscription.snapshot");
    assert_eq!(
        baseline.notifications[0]["params"]["live_blocks"][0]["rev"],
        "1"
    );
    assert_eq!(
        baseline.notifications.last().unwrap()["method"],
        "subscription.synced"
    );
    let mut sub = baseline.subscription;
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    live(&f, "2", "hello world");
    let updates = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["params"]["text"], "hello world");
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
}
#[test]
fn resume_events_during_replay_and_finalize_after_cut_are_exactly_once() {
    let f = Fixture::new();
    let first = f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "partial");
    let baseline = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let second = f.append("s-a", "message.checkpoint", json!({"message_id":"m-a"}));
    let replay = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&baseline.subscription.key, first))),
        )
        .unwrap();
    assert_eq!(event_gseq(&replay.notifications), vec![second]);
    assert_eq!(replay.notifications[1]["method"], "stream.snapshot");
    assert_eq!(
        replay.notifications.last().unwrap()["method"],
        "subscription.synced"
    );
    // 模拟旧补发帧还在网络排队时发生提交 / Commit while old replay frames are still queued on the network.
    live(&f, "2", "complete");
    let third = f
        .server
        .dispatcher
        .commit(|s| {
            Ok(append(
                s,
                "s-a",
                "message.finalized",
                json!({"message_id":"m-a","content_ref":"durable"}),
            ))
        })
        .unwrap();
    let fourth = f.append("s-a", "run.finished", json!({}));
    let mut sub = replay.subscription;
    let tail = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(event_gseq(&tail), vec![third, fourth]);
    assert!(!tail.iter().any(|v| v["method"] == "stream.snapshot"));
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    let mut seen = event_gseq(&replay.notifications);
    seen.extend(event_gseq(&tail));
    assert_eq!(seen, vec![second, third, fourth]);
    assert!(f
        .server
        .dispatcher
        .set_live(LiveBlock { reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: "3".into(),
            text: "stale".into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .is_err());
}
#[test]
fn finalized_before_cut_has_no_stale_snapshot_even_for_external_store_writer() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "8", "pending");
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    f.append("s-a", "message.finalized", json!({"message_id":"m-a"}));
    let replay = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 1))),
        )
        .unwrap();
    assert_eq!(event_gseq(&replay.notifications), vec![2]);
    assert!(!replay
        .notifications
        .iter()
        .any(|m| m["method"] == "stream.snapshot"));
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    assert_eq!(b.notifications[0]["params"]["live_blocks"], json!([]));
}
#[test]
fn concurrent_commit_around_replay_barrier_never_loses_or_duplicates() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "x");
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let store = f.server.auth.store.clone();
    let dispatcher = f.server.dispatcher.clone();
    let barrier = Arc::new(Barrier::new(2));
    let b2 = barrier.clone();
    let worker = std::thread::spawn(move || {
        b2.wait();
        for i in 0..80 {
            append(
                &store,
                "s-a",
                "message.checkpoint",
                json!({"message_id":"m-a","i":i}),
            );
        }
        dispatcher
            .commit(|s| {
                Ok(append(
                    s,
                    "s-a",
                    "message.finalized",
                    json!({"message_id":"m-a"}),
                ))
            })
            .unwrap();
    });
    barrier.wait();
    let replay = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 1))),
        )
        .unwrap();
    worker.join().unwrap();
    let mut sub = replay.subscription;
    let mut replay_messages = replay.notifications;
    while sub.replay_pending() {
        replay_messages.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let mut tail = f.server.dispatcher.poll(&mut sub).unwrap();
    while sub.replay_pending() {
        tail.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let mut seen = event_gseq(&replay_messages);
    seen.extend(event_gseq(&tail));
    assert_eq!(seen, (2..=82).collect::<Vec<_>>());
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    let snapshots: Vec<_> = replay_messages
        .iter()
        .filter(|m| m["method"] == "stream.snapshot")
        .collect();
    if sub.through
        == replay.acceptance["cut_gseq"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    {
        assert!(snapshots.is_empty());
    }
    assert!(!tail.iter().any(|m| m["method"] == "stream.snapshot"));
}
#[test]
fn subscription_keys_cursor_validation_filters_and_global_watermark() {
    let f = Fixture::new();
    f.append("s-a", "input.enqueued", json!({}));
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let key = b.subscription.key.clone();
    let mut req = f.request("baseline", None);
    req.session_ids.push("s-a".into());
    assert_eq!(
        f.server
            .dispatcher
            .begin(&f.admin, req)
            .unwrap()
            .subscription
            .key,
        key
    );
    let mut req = f.request("baseline", None);
    req.include_global = false;
    assert_ne!(
        f.server
            .dispatcher
            .begin(&f.admin, req)
            .unwrap()
            .subscription
            .key,
        key
    );
    let (reader, _) = f.child(vec![DeviceScope::Read]);
    assert_ne!(
        f.server
            .dispatcher
            .begin(&reader, f.request("baseline", None))
            .unwrap()
            .subscription
            .key,
        key
    );
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&f.admin, f.request("resume", None))
        ),
        -32602
    );
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&f.admin, f.request("baseline", Some(f.cursor(&key, 0))))
        ),
        -32602
    );
    let mut c = f.cursor(&key, 0);
    c.log_epoch = "wrong".into();
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&f.admin, f.request("resume", Some(c)))
        ),
        -32011
    );
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&f.admin, f.request("resume", Some(f.cursor("wrong", 0))))
        ),
        -32011
    );
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&f.admin, f.request("resume", Some(f.cursor(&key, 3))))
        ),
        -32013
    );
    for value in ["-1", "01", "1.0", "18446744073709551616", ""] {
        let mut c = f.cursor(&key, 0);
        c.gseq = value.into();
        assert_eq!(
            err_code(
                f.server
                    .dispatcher
                    .begin(&f.admin, f.request("resume", Some(c)))
            ),
            -32602
        );
    }
    let mut sub = b.subscription;
    f.server.dispatcher.poll(&mut sub).unwrap();
    let last = f.append("s-other", "input.enqueued", json!({}));
    let tail = f.server.dispatcher.poll(&mut sub).unwrap();
    assert!(event_gseq(&tail).is_empty());
    assert_eq!(tail[0]["method"], "subscription.watermark");
    assert_eq!(tail[0]["params"]["gseq"], last.to_string());
}
#[test]
fn replay_empty_exact_h_expired_cursor_and_scope_edges() {
    let f = Fixture::new();
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    assert_eq!(b.acceptance["cut_gseq"], "0");
    let r = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 0))),
        )
        .unwrap();
    assert_eq!(r.notifications.len(), 1);
    let (sender, _) = f.child(vec![DeviceScope::Send]);
    assert_eq!(
        err_code(
            f.server
                .dispatcher
                .begin(&sender, f.request("baseline", None))
        ),
        -32002
    );
    f.append("s-a", "input.enqueued", json!({}));
    f.append("s-a", "input.enqueued", json!({}));
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM event WHERE gseq=1", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        err_code(f.server.dispatcher.begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 0)))
        )),
        -32012
    );
    assert!(f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 2)))
        )
        .is_ok());
}
#[test]
fn live_revision_boundaries_and_private_management_events() {
    let f = Fixture::new();
    live(&f, "1", "a");
    for rev in ["1", "0", "-1", "18446744073709551616"] {
        assert!(f
            .server
            .dispatcher
            .set_live(LiveBlock { reasoning: String::new(),
                session_id: "s-a".into(),
                message_id: "m-a".into(),
                rev: rev.into(),
                text: "bad".into(),
                thinking_tokens: None,
                updated_at_ms: None,
            })
            .is_err());
    }
    live(&f, "2", "ab");
    f.append("global", "device.changed", json!({"device_id":"private"}));
    let (reader, _) = f.child(vec![DeviceScope::Read]);
    let b = f
        .server
        .dispatcher
        .begin(&reader, f.request("baseline", None))
        .unwrap();
    assert_eq!(b.notifications[0]["params"]["timeline"], json!([]));
    assert_eq!(b.acceptance["cut_gseq"], "2");
}

// 慢探针只占后台工作者，不占 WS select 循环 / A slow probe occupies a worker, never the WS select loop.
#[test]
fn usage_refresh_does_not_block_same_socket_events_or_interrupt() {
    let mut f = Fixture::new();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(assert_usage_refresh_does_not_block(&mut f));
    // Let the runtime join the detached turn and connection tasks before removing the store.
    drop(rt);
    let Fixture { server, _dir, .. } = f;
    drop(server);
    _dir.close().expect("usage test released its store");
}

async fn assert_usage_refresh_does_not_block(f: &mut Fixture) {
    use harness_providers::agy_bridge::{AgyBridge,AgyBridgeConfig,AgyCommandRunner,SpawnedAgyTurn};
    use harness_server::runtime_bridge::{ProviderRegistry,ProviderEntry,RuntimeService};
    use harness_types::{ProviderError,ProviderId,Tier,ThinkingLevel,TierBindingInfo,TierBindingTarget};
    use std::{path::Path,sync::atomic::{AtomicUsize,Ordering}};
    use tokio_util::sync::CancellationToken;
    struct Slow(AtomicUsize);
    impl AgyCommandRunner for Slow {
        fn version(&self,_:&Path)->Result<String,ProviderError>{Ok("fake".into())}
        fn usage(&self,_:&Path)->Result<String,ProviderError>{unreachable!()}
        fn usage_for_account(&self,_:&Path,_:Option<&Path>,cancel:&CancellationToken,_:Duration)->Result<String,ProviderError>{
            self.0.fetch_add(1,Ordering::SeqCst);
            while !cancel.is_cancelled(){std::thread::sleep(Duration::from_millis(5));}
            Err(ProviderError::Cancelled)
        }
        fn mcp_add(&self,_:&Path,_:&str)->Result<(),ProviderError>{Ok(())}
        fn spawn_turn(&self,_:&Path,_:&[String],_:&Path,_:&str,_:&[(String,String)])->Result<SpawnedAgyTurn,ProviderError>{unreachable!()}
    }
    struct NeverModel(Arc<std::sync::atomic::AtomicBool>);
    impl harness_providers::RequestProvider for NeverModel {
        fn capabilities(&self)->harness_types::RequestCapabilities {harness_types::RequestCapabilities::native_api(300)}
        fn prepare(&self,r:harness_types::PreparedRequest)->Result<harness_types::WireRequest,ProviderError> {
            Ok(harness_types::WireRequest {request_key:r.run_id.to_string(),provider_id:r.provider_id,model_id:r.model_id,wire_hash:"test".into(),payload:json!({})})
        }
        fn start(&self,_:harness_types::WireRequest,_:CancellationToken)->harness_providers::BoxFuture<Result<harness_providers::ModelStream,ProviderError>> {
            self.0.store(true,Ordering::SeqCst);
            Box::pin(async {Ok(Box::pin(futures_util::stream::pending()) as harness_providers::ModelStream)})
        }
    }
    let runner=Arc::new(Slow(AtomicUsize::new(0)));
    let registry=Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    registry.set_agy_bridge(Arc::new(AgyBridge::with_runner(AgyBridgeConfig {agents_dir:None,auto_register_mcp:false,..Default::default()},runner.clone())));
    registry.register(ProviderEntry{id:"agy".into(),kind:"agy".into(),base_url:"cli://agy".into(),models:vec!["gemini-4-hydrogen-high".into()],has_key:true,provider:None});
    let model_started=Arc::new(std::sync::atomic::AtomicBool::new(false));
    registry.register(ProviderEntry{id:"test".into(),kind:"anthropic".into(),base_url:"".into(),models:vec!["one".into()],has_key:true,provider:Some(Arc::new(NeverModel(model_started.clone())))});
    let runtime=Arc::new(RuntimeService::new(f.server.auth.store.clone(),f.server.dispatcher.clone(),registry,vec![TierBindingInfo{tier:Tier::Med,primary:TierBindingTarget {provider_id:ProviderId::new("test"),model_id:"one".into(),default_thinking:ThinkingLevel::Medium},fallback:None}]).unwrap());
    let sid=runtime.session_create(&f.admin,json!({"workspace_id":"usage-test","command":{"id":"usage-create","created_at_ms":auth::now_ms()}})).unwrap()["session_id"].as_str().unwrap().to_owned();
    let accepted=runtime.turn_send(&f.admin,json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"run until interrupted"}],"command":{"id":"usage-running","created_at_ms":auth::now_ms()}})).await.unwrap();
    assert_eq!(accepted["status"],"queued");
    tokio::time::timeout(Duration::from_secs(3),async {while !model_started.load(Ordering::SeqCst){tokio::task::yield_now().await;}}).await.unwrap();
    let run_id=f.server.auth.store.list_events(&sid,0,1000).unwrap().into_iter().find(|e|e.event_type=="run.started").unwrap().payload_json["run_id"].as_str().unwrap().to_owned();
    f.server=f.server.clone().with_runtime(runtime.clone());
    let running=Running::start(f).await;
    let mut ws=running.connect(Some(&f.token),None,true).await.unwrap();initialize(&mut ws).await;
    call(&mut ws,"sub","event.subscribe",json!({"session_ids":[sid],"include_global":false,"mode":"baseline"})).await;
    loop {if recv(&mut ws).await["method"]=="subscription.synced" {break;}}
    // 1 发 usage.get；2 在探针未完成时必须收到快照 / Request usage; receive snapshot while probe still hangs.
    let res=tokio::time::timeout(Duration::from_secs(1),call(&mut ws,"usage","usage.get",json!({}))).await.unwrap();
    assert_eq!(res["result"]["refreshing"],true);assert_eq!(res["result"]["stale"],true);
    tokio::time::timeout(Duration::from_secs(2),async {while runner.0.load(Ordering::SeqCst)==0{tokio::task::yield_now().await;}}).await.unwrap();
    // 3 推事件并发送中断；4 两者在同一连接都立刻可见 / Publish an event and interrupt; both arrive on the same socket promptly.
    f.append(&sid,"provider.warning",json!({"message":"usage concurrent event"}));
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":"interrupt","method":"turn.interrupt","params":{"session_id":sid,"run_id":run_id,"command":{"id":"usage-interrupt","created_at_ms":auth::now_ms()}}}).to_string())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2),async {
        let mut event=false;let mut interrupted=false;
        while !event || !interrupted {let frame=recv(&mut ws).await;
            if frame["params"]["type"]=="provider.warning" {event=true;}
            if frame["id"]=="interrupt" {assert_eq!(frame["result"]["status"],"requested","{frame}");interrupted=true;}
        }
    }).await.unwrap();
    assert_eq!(runner.0.load(Ordering::SeqCst),1);
    runtime.shutdown().await;
    drop(runtime);
    drop(ws);running.stop().await;
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
struct Running {
    url: String,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}
impl Running {
    async fn start(f: &Fixture) -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, rx) = tokio::sync::oneshot::channel();
        let router = f.server.clone().router();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        Self {
            url: format!("ws://127.0.0.1:{port}/rpc"),
            stop,
            task,
        }
    }
    async fn connect(
        &self,
        token: Option<&str>,
        origin: Option<&str>,
        protocol: bool,
    ) -> std::result::Result<Ws, tungstenite::Error> {
        let mut r = self.url.clone().into_client_request().unwrap();
        r.headers_mut()
            .insert("host", "127.0.0.1:8787".parse().unwrap());
        if let Some(t) = token {
            r.headers_mut()
                .insert("authorization", format!("Bearer {t}").parse().unwrap());
        }
        if let Some(o) = origin {
            r.headers_mut().insert("origin", o.parse().unwrap());
        }
        if protocol {
            r.headers_mut()
                .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
        }
        tokio_tungstenite::connect_async(r).await.map(|(s, _)| s)
    }
    async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
}
async fn recv(ws: &mut Ws) -> Value {
    let m = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(m.to_text().unwrap()).unwrap()
}
async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
    ))
    .await
    .unwrap();
    recv(ws).await
}
async fn initialize(ws: &mut Ws) -> Value {
    call(ws,"init","initialize",json!({"client":{"name":"test","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"test"})).await
}
async fn replay_features(ws: &mut Ws, features: &[&str]) {
    let initialized = call(ws, "init", "initialize", json!({
        "client":{"name":"test","version":"1"}, "protocol":{"major":1,"min_minor":0,"max_minor":0},
        "features":features, "client_instance_id":"test"
    })).await;
    for feature in features {
        assert_eq!(initialized["result"]["capabilities"][*feature], true);
    }
}

#[tokio::test]
async fn device_list_only_returns_active_user_devices() {
    let f = Fixture::new();
    f.server.auth.store.write_with(|tx, _| {
        tx.execute_batch("INSERT INTO device
            (id, label, client_kind, token_hash, scopes_json, created_at_ms, expires_at_ms, revoked_at_ms)
            VALUES ('internal-test', 'internal test', 'internal', 'internal-test', '[]', 1, NULL, NULL),
                   ('expired', 'Phone', 'native', 'expired', '[]', 1, 2, NULL),
                   ('revoked', 'Browser', 'web', 'revoked', '[]', 1, NULL, 2),
                   ('user-tools', 'harness-tools', 'native', 'user-tools', '[]', 1, NULL, NULL)")?;
        Ok(())
    }).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let reply = call(&mut ws, "list", "device.list", json!({})).await;
    let ids: Vec<_> = reply["result"]["items"].as_array().unwrap().iter()
        .map(|item| item["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["local-admin", "user-tools"]);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn oversized_rpc_reply_returns_error_without_closing_connection() {
    let f = Fixture::new();
    let label = "x".repeat(harness_types::rpc::MAX_WS_FRAME_BYTES);
    f.server.auth.store.register_device(
        harness_types::DeviceId::new("oversized"), label, "native", "oversized-test", &[], 1,
    ).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let reply = call(&mut ws, "large", "device.list", json!({})).await;
    assert_eq!(reply["id"], "large");
    assert_eq!(reply["error"]["data"]["code_name"], "RESULT_TOO_LARGE");
    assert!(reply.get("result").is_none());

    f.server.auth.store.write_with(|tx, _| {
        tx.execute("UPDATE device SET label = 'Phone' WHERE id = 'oversized'", [])?;
        Ok(())
    }).unwrap();
    let next = call(&mut ws, "next", "device.list", json!({})).await;
    assert_eq!(next["id"], "next");
    assert_eq!(next["result"]["items"].as_array().unwrap().len(), 2);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_read_reply_arrives_before_replay_synced() {
    let f = Fixture::new();
    let rows = 4 * harness_server::replay::PAGE_ROWS;
    history(&f, "s-a", rows, 1024);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    ws.feed(Message::text(json!({"jsonrpc":"2.0","id":"sub","method":"event.subscribe",
        "params":{"session_ids":["s-a"],"include_global":false,"mode":"baseline"}}).to_string())).await.unwrap();
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":"list","method":"device.list",
        "params":{}}).to_string())).await.unwrap();

    let accepted = recv(&mut ws).await;
    assert_eq!(accepted["id"], "sub");
    let key = accepted["result"]["subscription_key"].as_str().unwrap();
    let mut chunks = 0;
    let mut replied = false;
    loop {
        let frame = recv(&mut ws).await;
        match frame["method"].as_str() {
            Some("subscription.snapshot") => {
                assert_eq!(frame["params"]["subscription_key"], key);
                chunks += 1;
            }
            Some("subscription.synced") => {
                assert_eq!(frame["params"]["subscription_key"], key);
                assert!(chunks > 1, "expected a multi-page replay");
                assert!(replied, "device.list reply must arrive before subscription.synced");
                break;
            }
            _ => {
                assert_eq!(frame["id"], "list", "{frame}");
                assert!(frame["result"]["items"].is_array(), "{frame}");
                assert!(!replied);
                replied = true;
            }
        }
    }
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_resubscribe_replaces_pending_replay() {
    let f = Fixture::new();
    history(&f, "s-a", 4 * harness_server::replay::PAGE_ROWS, 1024);
    history(&f, "s-b", 2 * harness_server::replay::PAGE_ROWS, 1024);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    ws.feed(Message::text(json!({"jsonrpc":"2.0","id":"first","method":"event.subscribe",
        "params":{"session_ids":["s-a"],"include_global":false,"mode":"baseline"}}).to_string())).await.unwrap();
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":"second","method":"event.subscribe",
        "params":{"session_ids":["s-b"],"include_global":false,"mode":"baseline"}}).to_string())).await.unwrap();

    let first = recv(&mut ws).await;
    assert_eq!(first["id"], "first");
    let first_key = first["result"]["subscription_key"].as_str().unwrap();
    let first_page = recv(&mut ws).await;
    assert_eq!(first_page["method"], "subscription.snapshot");
    assert_eq!(first_page["params"]["subscription_key"], first_key);
    assert_eq!(first_page["params"]["complete"], false);
    let second_key = loop {
        let frame = recv(&mut ws).await;
        if frame["id"] == "second" {
            break frame["result"]["subscription_key"].as_str().unwrap().to_owned();
        }
        assert_eq!(frame["method"], "subscription.snapshot", "first replay must not sync before replacement: {frame}");
        assert_eq!(frame["params"]["subscription_key"], first_key);
    };
    assert_ne!(second_key, first_key);
    let mut chunks = 0;
    loop {
        let frame = recv(&mut ws).await;
        assert_eq!(frame["params"]["subscription_key"], second_key, "old subscription frame after replacement: {frame}");
        match frame["method"].as_str() {
            Some("subscription.snapshot") => chunks += 1,
            Some("subscription.synced") => {
                assert!(chunks > 1, "expected a multi-page replacement replay");
                break;
            }
            _ => panic!("unexpected replay frame: {frame}"),
        }
    }
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn websocket_handshake_waiting_for_read_pool_does_not_block_worker() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Arc::new(std::sync::Mutex::new(held));
    let mut readers = Vec::new();
    for _ in 0..f.server.auth.store.read_pool_size() {
        let store = f.server.auth.store.clone();
        let held = held.clone();
        let (ready, ready_rx) = tokio::sync::oneshot::channel();
        readers.push(std::thread::spawn(move || store.read_with(|_| {
            ready.send(()).unwrap();
            // Give a regressed single-threaded runtime a way out so the test fails rather than hangs.
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(4));
            Ok(())
        }).unwrap()));
        ready_rx.await.unwrap();
    }

    let mut ws = {
        let start = std::time::Instant::now();
        let connection = running.connect(Some(&f.token), None, true);
        tokio::pin!(connection);
        let pending = tokio::time::timeout(Duration::from_millis(150), &mut connection).await;
        // While the upgrade is pending, the only Tokio worker can still serve other work.
        let health = f.server.clone().router().oneshot(Request::builder().uri("/healthz")
            .header("host", "127.0.0.1:8787").body(Body::empty()).unwrap()).await.unwrap();
        let elapsed = start.elapsed();
        drop(release);
        for reader in readers { reader.join().unwrap(); }
        assert!(pending.is_err() && elapsed < Duration::from_secs(3),
            "the upgrade should wait for a connection without blocking the runtime ({elapsed:?})");
        assert_eq!(health.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(3), connection).await.unwrap().unwrap()
    };
    assert_eq!(initialize(&mut ws).await["id"], "init");
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

fn enable_parallel_read_test_runtime(f: &mut Fixture) {
    use harness_providers::claude_bridge::{ClaudeBridge, ClaudeBridgeConfig};
    use harness_server::runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService};
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};

    let registry = Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(ClaudeBridgeConfig::default())));
    registry.register(ProviderEntry {
        id: "fixture".into(), kind: "anthropic".into(), base_url: "https://fixture.invalid".into(),
        models: vec!["model".into()], has_key: false, provider: None,
    });
    let runtime = RuntimeService::new(f.server.auth.store.clone(), f.server.dispatcher.clone(), registry,
        vec![TierBindingInfo { tier: Tier::Med, primary: TierBindingTarget {
            provider_id: ProviderId::new("fixture"), model_id: "model".into(), default_thinking: ThinkingLevel::Medium,
        }, fallback: None }]).unwrap();
    f.server = f.server.clone().with_runtime(Arc::new(runtime));
}

fn parallel_read_request(id: &str, method: &str, params: Value) -> Message {
    Message::text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_parallel_read_does_not_block_normal_request() {
    let mut f = Fixture::new();
    enable_parallel_read_test_runtime(&mut f);
    let slots = f.server.rpc_read_slots();
    let held = slots.try_acquire_many(slots.available_permits() as u32).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    ws.feed(parallel_read_request("read", "usage.get", json!({}))).await.unwrap();
    ws.send(parallel_read_request("normal", "device.list", json!({}))).await.unwrap();

    let first = recv(&mut ws).await;
    assert_eq!(first["id"], "normal", "normal request must overtake the read waiting for a permit: {first}");
    assert!(first["result"]["items"].is_array(), "{first}");
    drop(held);
    let read = recv(&mut ws).await;
    assert_eq!(read["id"], "read");
    assert!(read["result"]["quota_buckets"].is_array(), "{read}");
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_catalog_reads_do_not_block_replay() {
    let mut f = Fixture::new();
    enable_parallel_read_test_runtime(&mut f);
    let slots = f.server.rpc_read_slots();
    let held = slots.try_acquire_many(slots.available_permits() as u32).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    ws.feed(parallel_read_request("providers", "provider.list", json!({}))).await.unwrap();
    ws.feed(parallel_read_request("tiers", "tier.list", json!({}))).await.unwrap();
    ws.send(parallel_read_request("replay", "event.subscribe", json!({
        "session_ids": [], "include_global": true, "mode": "baseline"
    }))).await.unwrap();
    let first = recv(&mut ws).await;
    assert_eq!(first["id"], "replay", "catalog queries waiting for permits must not block replay: {first}");
    assert!(first["result"]["subscription_key"].is_string(), "{first}");
    loop {
        let frame = recv(&mut ws).await;
        if frame["method"] == "subscription.synced" { break; }
        assert_eq!(frame["method"], "subscription.snapshot", "{frame}");
    }
    drop(held);
    let mut pending = std::collections::BTreeSet::from(["providers", "tiers"]);
    for _ in 0..2 {
        let reply = recv(&mut ws).await;
        let id = reply["id"].as_str().unwrap_or("");
        assert!(pending.remove(id), "{reply}");
        assert!(reply["result"][if id == "providers" { "items" } else { "tiers" }].is_array(), "{reply}");
    }
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_parallel_read_observes_preceding_write() {
    let mut f = Fixture::new();
    enable_parallel_read_test_runtime(&mut f);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    ws.feed(parallel_read_request("create", "session.create", json!({
        "title":"Visible after write", "workspace_id":"default",
        "command":{"id":"parallel-order-create","created_at_ms":auth::now_ms()}
    }))).await.unwrap();
    ws.send(parallel_read_request("list", "session.list", json!({}))).await.unwrap();

    let created = recv(&mut ws).await;
    assert_eq!(created["id"], "create");
    let sid = created["result"]["session_id"].as_str().expect("session.create succeeded");
    let listed = recv(&mut ws).await;
    assert_eq!(listed["id"], "list");
    let items = listed["result"]["items"].as_array().unwrap();
    assert!(items.iter().any(|item| item["session_id"] == sid && item["title"] == "Visible after write"));
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_parallel_read_cap_backpressures_without_disconnect() {
    let mut f = Fixture::new();
    enable_parallel_read_test_runtime(&mut f);
    let slots = f.server.rpc_read_slots();
    let held = slots.try_acquire_many(slots.available_permits() as u32).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let mut expected = std::collections::BTreeSet::new();
    // 多于 rpc.rs 的 PARALLEL_READ_CAP（16）/ More than PARALLEL_READ_CAP in rpc.rs.
    for i in 0..20 {
        let id = format!("read-{i}");
        ws.feed(parallel_read_request(&id, "usage.get", json!({}))).await.unwrap();
        expected.insert(id);
    }
    ws.send(parallel_read_request("normal", "device.list", json!({}))).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(150), ws.next()).await.is_err(),
        "the read cap must hold back later requests, not reply or close while all permits are held");
    drop(held);
    let mut normal = false;
    for _ in 0..=20 {
        let reply = recv(&mut ws).await;
        let id = reply["id"].as_str().unwrap();
        if id == "normal" {
            assert!(!normal && reply["result"]["items"].is_array(), "{reply}");
            normal = true;
        } else {
            assert!(expected.remove(id) && reply["result"]["quota_buckets"].is_array(), "{reply}");
        }
    }
    assert!(normal && expected.is_empty());
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[test]
fn websocket_parallel_read_keeps_permit_until_detached_job_finishes() {
    let f = Fixture::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2)
        .max_blocking_threads(1).enable_all().build().unwrap();
    rt.block_on(async {
        let slots = f.server.rpc_read_slots();
        let total = f.server.auth.store.read_pool_size().saturating_sub(1).max(1);
        assert_eq!(slots.available_permits(), total);
        let held = slots.try_acquire_many((total - 1) as u32).unwrap();
        history(&f, "s-a", 1, 16);
        let running = Running::start(&f).await;
        let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
        initialize(&mut ws).await;

        // Occupy the only blocking worker so the dispatched read cannot finish before close.
        let (started, ready) = tokio::sync::oneshot::channel();
        let (unblock, wait) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = wait.recv();
        });
        tokio::time::timeout(Duration::from_secs(3), ready).await.unwrap().unwrap();
        ws.send(parallel_read_request("detached", "session.events", json!({"session_id":"s-a"}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while slots.available_permits() != 0 { tokio::task::yield_now().await; }
        }).await.expect("read must acquire the last global permit");
        ws.close(None).await.unwrap();
        drop(ws);
        tokio::time::timeout(Duration::from_secs(3), async {
            while f.server.auth.connection_count(&f.admin) != 0 { tokio::task::yield_now().await; }
        }).await.expect("the old connection must close with the blocking job in flight");
        assert_eq!(slots.available_permits(), 0, "dropping the connection must not free the job's slot");
        unblock.send(()).unwrap();
        worker.await.unwrap();

        let mut next = running.connect(Some(&f.token), None, true).await.unwrap();
        initialize(&mut next).await;
        let reply = call(&mut next, "new", "session.events", json!({"session_id":"s-a"})).await;
        assert_eq!(reply["id"], "new");
        assert_eq!(reply["result"]["events"].as_array().unwrap().len(), 1);
        drop(held);
        assert_eq!(slots.available_permits(), total);
        next.close(None).await.unwrap();
        drop(next);
        running.stop().await;
    });
}

async fn baseline_until_synced(ws: &mut Ws) -> (Vec<Value>, Option<String>, usize) {
    let mut events = Vec::new();
    let mut earlier = None;
    let mut bytes = 0;
    loop {
        let wire = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
        let text = wire.to_text().unwrap();
        bytes += text.len();
        let frame: Value = serde_json::from_str(text).unwrap();
        match frame["method"].as_str() {
            Some("subscription.synced") => return (events, earlier, bytes),
            Some("subscription.snapshot") => {
                earlier = frame["params"]["history_before_seq"].as_str().map(str::to_owned);
                events.extend(frame["params"]["timeline"].as_array().unwrap().iter().cloned());
            }
            _ => panic!("unexpected replay frame: {frame}"),
        }
    }
}

#[tokio::test]
async fn timeline_window_keeps_legacy_wire_and_pages_back_without_loss() {
    let f = Fixture::new();
    let sid = "s-a";
    let big = "界個🦀 line\n".repeat(3800);
    let mut expected_tool_seq = 0;
    f.append(sid, "session.created", json!({"title":"Large synthetic session"}));
    for turn in 0..73 {
        f.append(sid, "input.enqueued", json!({"input_id":format!("i-{turn}"), "text":"question"}));
        for step in 0..6 {
            let output = if step == 0 { big.clone() } else { "tool output line\n".repeat(120) };
            let seq = f.append(sid, "tool.state", json!({
                "call_id": format!("{turn}-{step}"), "name":"read", "state":"completed", "output": output,
                "display":{"kind":"detail", "body": [1, "二"]}, "error": null
            }));
            if step == 0 { expected_tool_seq = seq; }
            f.append(sid, "context.bridge_action", json!({"description":"bridge internals ".repeat(190)}));
            f.append(sid, "message.finalized", json!({"message_id":format!("m-{turn}-{step}"),"role":"assistant","text":"answer"}));
            f.append(sid, "note.recorded", json!({"note_id":format!("n-{turn}-{step}"),"content":"note"}));
        }
    }
    let running = Running::start(&f).await;
    let mut old = running.connect(Some(&f.token), None, true).await.unwrap();
    let mut web = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut old).await;
    replay_features(&mut web, &["timeline_window_v1"]).await;
    let params = json!({"session_ids":[sid],"include_global":false,"mode":"baseline"});
    let old_accept = call(&mut old,"subscribe","event.subscribe",params.clone()).await;
    assert!(old_accept.get("result").is_some());
    let (legacy, legacy_boundary, legacy_bytes) = baseline_until_synced(&mut old).await;
    let new_accept = call(&mut web,"subscribe","event.subscribe",params).await;
    assert!(new_accept.get("result").is_some());
    let (recent, mut earlier, recent_bytes) = baseline_until_synced(&mut web).await;
    println!("first-screen WebSocket JSON payload: {legacy_bytes} B legacy / {recent_bytes} B timeline window ({} total events / {} baseline events)", legacy.len(), recent.len());
    assert!(recent_bytes * 3 < legacy_bytes);
    assert_eq!(legacy.len(), 1826);
    assert_eq!(legacy_boundary, None);
    assert_eq!(recent.iter().filter(|e| e["type"] == "input.enqueued").count(), 8);
    let tool_seq = expected_tool_seq.to_string();
    let select_tool = |events: &[Value]| events.iter().find(|e| e["gseq"] == tool_seq).unwrap().clone();
    assert_eq!(select_tool(&legacy)["data"]["output"], big);
    assert!(legacy.iter().any(|e| e["type"] == "context.bridge_action" && e["data"]["description"].is_string()));
    let projected = select_tool(&recent);
    assert_eq!(projected["data"]["replay_content_deferred"], true);
    assert!(projected["data"].get("output").is_none());
    assert!(recent.iter().filter(|e| e["type"] == "context.bridge_action").all(|e| e["data"] == json!({})));
    let mut offset = 0;
    let mut body = String::new();
    let mut content_pages = 0;
    loop {
        let reply = call(&mut web,"detail","tool.content",json!({"session_id":sid,"seq":projected["seq"],"offset":offset})).await;
        body.push_str(reply["result"]["text"].as_str().unwrap());
        content_pages += 1;
        let Some(next) = reply["result"]["next_offset"].as_u64() else { break; };
        assert!(next > offset);
        offset = next;
    }
    assert!(content_pages > 1);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"output":big,"display":{"kind":"detail","body":[1,"二"]},"error":null}));
    let not_tool = call(&mut web, "detail", "tool.content", json!({"session_id":sid,"seq":"1"})).await;
    assert!(not_tool.get("error").is_some());

    let ids = |events: &[Value]| events.iter().map(|e| e["event_id"].as_str().unwrap().to_owned()).collect::<std::collections::BTreeSet<_>>();
    let mut seen = ids(&recent);
    let mut paged = std::collections::BTreeSet::new();
    while let Some(before) = earlier.take() {
        let mut after = "0".to_string();
        let mut first = true;
        loop {
            let mut request = json!({"session_id":sid,"bounded":true,"timeline_v1":true,"after_seq":after,"before_seq":before});
            if first { request["recent"] = json!(true); }
            let reply = call(&mut web,"history","session.events",request).await;
            let result = &reply["result"];
            let events = result["events"].as_array().unwrap();
            for event in events {
                let id = event["event_id"].as_str().unwrap().to_string();
                let seq: u64 = event["seq"].as_str().unwrap().parse().unwrap();
                assert!(seq > after.parse::<u64>().unwrap() && seq < before.parse::<u64>().unwrap());
                assert!(paged.insert(id.clone()), "two history pages contain {id}");
                assert!(seen.insert(id), "history repeats an already delivered event");
            }
            if first { earlier = result["history_before_seq"].as_str().map(str::to_owned); }
            first = false;
            let Some(next) = result["next_cursor"].as_str() else { break; };
            assert!(next.parse::<u64>().unwrap() > after.parse::<u64>().unwrap());
            after = next.to_string();
        }
    }
    assert_eq!(seen, ids(&legacy));
    drop(web);
    drop(old);
    running.stop().await;
}

#[tokio::test]
async fn compact_baseline_is_opt_in_and_preserves_used_payloads_and_order() {
    let f = Fixture::new();
    let sid = "s-a";
    let reasoning = "🦀 one more inference step ".repeat(32);
    let partial_text = "original stream with markup ".repeat(20);
    let visible_text = "final formatted text ".repeat(25);
    let context = json!({"context_tokens":4,"context_window":40,"used_percent":10,"source":"reported_canonical","observed_at_ms":100});
    let note = json!({"note_id":"keep-note","kind":"progress","content":"ledger"});
    let tool_display = json!({"kind":"generic","body":"shown"});
    for turn in 0..8 {
        f.append(sid, "input.enqueued", json!({"input_id":format!("i{turn}"),"text":"question"}));
        for step in 0..12 {
            let message = format!("m-{turn}-{step}");
            f.append(sid, "message.part", json!({"message_id":message,"kind":"reasoning","text":reasoning}));
            for n in 0..4 {
                f.append(sid, "tool.state", json!({"call_id":format!("{turn}-{step}-{n}"),"name":"run_code","state":"completed",
                    "display":tool_display,"output":"shown", "images":[{"id":"keep"}],"h_summary":{"detail":"tool batch counters ".repeat(24)}}));
                f.append(sid, "job.changed", json!({"job_id":format!("fg-{turn}-{step}-{n}"),"background":false,"command_summary":"foreground only ".repeat(18)}));
                f.append(sid, "usage.recorded", json!({"detail":"metering internals ".repeat(21),"cache_ttl_remaining_ms":4100}));
                f.append(sid, "decision.completed", json!({"details":"audit ".repeat(45)}));
                f.append(sid, "file.change", json!({"path":"internal/path.txt","diff":"a line ".repeat(22)}));
            }
            f.append(sid, "message.part", json!({"message_id":message,"kind":"text","text":partial_text}));
            f.append(sid, "message.finalized", json!({"message_id":message,"role":"assistant","text":visible_text,"reasoning":reasoning}));
            f.append(sid, "context.usage", context.clone());
        }
    }
    f.append(sid, "note.recorded", note.clone());
    f.append(sid, "job.changed", json!({"job_id":"bg","background":true,"kind":"exec","state":"running","command_summary":"command","internal":"unused"}));
    f.append(sid, "job.changed", json!({"job_id":"bg","background":true,"state":"succeeded","output_summary":"result","internal":"unused"}));
    let server = Running::start(&f).await;
    let mut compat = server.connect(Some(&f.token), None, true).await.unwrap();
    let mut modern = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut compat, &["timeline_window_v1", "baseline_resume_v1"]).await;
    replay_features(&mut modern, &["timeline_window_v1", "baseline_resume_v1", "baseline_compact_v1"]).await;
    let params = json!({"session_ids":[sid],"include_global":true,"mode":"baseline"});
    let legacy = call(&mut compat, "sub", "event.subscribe", params.clone()).await;
    let new = call(&mut modern, "sub", "event.subscribe", params).await;
    assert_eq!(legacy["result"]["cut_gseq"], new["result"]["cut_gseq"]);
    assert_ne!(legacy["result"]["subscription_key"], new["result"]["subscription_key"]);
    let (full, _, full_bytes) = baseline_until_synced(&mut compat).await;
    let (compact, _, compact_bytes) = baseline_until_synced(&mut modern).await;
    println!("first-screen WebSocket JSON payload: {full_bytes} B before / {compact_bytes} B compact ({} events)", full.len());
    assert!(compact_bytes * 4 < full_bytes * 3);
    assert_eq!(full.len(), compact.len());
    for (old, new) in full.iter().zip(&compact) {
        for key in ["type","seq","gseq","event_id","operation_id","run_id","at_ms"] { assert_eq!(old[key], new[key]); }
        match old["type"].as_str().unwrap() {
            "message.finalized" => {
                assert_eq!(old["data"]["reasoning"], reasoning);
                assert!(new["data"].get("reasoning").is_none());
                let reference = new["data"]["baseline_from_parts"]["reasoning"].as_str().unwrap();
                let part = full.iter().find(|part| part["gseq"] == reference).unwrap();
                assert_eq!(part["type"], "message.part");
                assert_eq!(part["data"]["message_id"], new["data"]["message_id"]);
                assert_eq!(part["data"]["text"], reasoning);
                assert_eq!(new["data"]["text"], visible_text, "non-identical final text must not be deduplicated");
            }
            "tool.state" => {
                assert!(old["data"]["h_summary"].is_object());
                assert!(new["data"].get("h_summary").is_none());
                for key in ["display","output","images","call_id","state"] { assert_eq!(old["data"][key], new["data"][key]); }
            }
            "usage.recorded" => assert_eq!(new["data"], json!({"cache_ttl_remaining_ms":4100})),
            "job.changed" if old["data"]["background"] == true => {
                assert_eq!(new["data"]["background"], true);
                assert!(new["data"].get("internal").is_none());
                for key in ["job_id","kind","state","command_summary","output_summary"] { assert_eq!(old["data"][key], new["data"][key]); }
            }
            "job.changed" | "decision.completed" | "file.change" => assert_eq!(new["data"], json!({})),
            _ => assert_eq!(old, new),
        }
    }
    drop(compat);
    drop(modern);
    server.stop().await;
}

#[tokio::test]
async fn compact_baseline_reconnect_does_not_reference_untracked_parts() {
    let f = Fixture::new();
    let sid = "s-a";
    let reasoning = "prior reasoning ".repeat(30);
    f.append(sid, "message.part", json!({"message_id":"crossing", "kind":"reasoning", "text":reasoning}));
    for _ in 0..31 { f.append(sid, "example", json!({})); }
    f.append(sid, "message.finalized", json!({"message_id":"crossing", "reasoning":reasoning}));
    f.append(sid, "message.part", json!({"message_id":"local", "kind":"reasoning", "text":reasoning}));
    f.append(sid, "message.finalized", json!({"message_id":"local", "reasoning":reasoning}));
    let server = Running::start(&f).await;
    let features = ["baseline_resume_v1", "baseline_compact_v1"];
    let mut first = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut first, &features).await;
    let mut params = json!({"session_ids":[sid],"include_global":false,"mode":"baseline"});
    let accepted = call(&mut first, "sub", "event.subscribe", params.clone()).await;
    let first_chunk = recv(&mut first).await;
    assert_eq!(first_chunk["params"]["timeline"].as_array().unwrap().len(), 32);
    params["baseline_checkpoint"] = first_chunk["params"]["baseline_checkpoint"].clone();
    drop(first);
    let mut second = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut second, &features).await;
    assert_eq!(call(&mut second, "sub", "event.subscribe", params).await["result"], accepted["result"]);
    let (replayed, _, _) = baseline_until_synced(&mut second).await;
    assert_eq!(replayed.len(), 3);
    assert_eq!(replayed[0]["data"]["reasoning"], reasoning);
    assert!(replayed[2]["data"].get("reasoning").is_none());
    assert_eq!(replayed[2]["data"]["baseline_from_parts"]["reasoning"], replayed[1]["gseq"]);
    drop(second);
    server.stop().await;
}

#[tokio::test]
async fn timeline_window_retains_crossing_run_and_bounds_oversized_tool_rows() {
    let f = Fixture::new();
    let sid = "s-a";
    f.append(sid, "input.enqueued", json!({"input_id":"earlier"}));
    let owner = f.append(sid, "input.enqueued", json!({"input_id":"owner"}));
    let started = f.append(sid, "run.started", json!({"input_ids":["owner"]}));
    for i in 0..10 { f.append(sid, "input.enqueued", json!({"input_id":format!("queued-{i}")})); }
    let tool = f.append(sid, "tool.state", json!({"call_id":"call", "name":"read", "output":"界".repeat(90_000)}));
    f.append(sid, "run.finished", json!({"status":"completed"}));
    let server = Running::start(&f).await;
    let mut ws = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut ws, &["timeline_window_v1"]).await;
    let sub = call(&mut ws,"subscribe","event.subscribe",json!({"session_ids":[sid],"include_global":false,"mode":"baseline"})).await;
    assert!(sub.get("result").is_some(), "{sub}");
    let (events, before, _) = baseline_until_synced(&mut ws).await;
    let seq = |n: u64| n.to_string();
    assert_eq!(events.first().unwrap()["gseq"], seq(owner));
    assert_eq!(before.as_deref(), events[0]["seq"].as_str());
    assert!(events.iter().any(|event| event["gseq"] == seq(started)));
    let projected = events.iter().find(|event| event["gseq"] == seq(tool)).unwrap();
    assert_eq!(projected["data"]["replay_content_deferred"], true);
    drop(ws);
    server.stop().await;
}

#[tokio::test]
async fn interrupted_baseline_resumes_at_signed_position_and_then_tails() {
    let f = Fixture::new();
    for i in 0..90 { f.append("s-a", "example", json!({"i":i})); }
    let running = Running::start(&f).await;
    let mut first = running.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut first, &["timeline_window_v1", "baseline_resume_v1"]).await;
    let subscribe = json!({"session_ids":["s-a"],"include_global":false,"mode":"baseline"});
    let accepted = call(&mut first, "subscribe", "event.subscribe", subscribe.clone()).await;
    let first_chunk = recv(&mut first).await;
    let cp = first_chunk["params"]["baseline_checkpoint"].as_str().unwrap();
    let mut already_received = first_chunk["params"]["timeline"].as_array().unwrap().clone();
    assert_eq!(already_received.len(), 32);
    drop(first);
    f.append("s-a", "example", json!({"i":90}));
    let mut next = running.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut next, &["timeline_window_v1", "baseline_resume_v1"]).await;
    let mut forged: Value = serde_json::from_str(cp).unwrap();
    forged["after"] = json!(1);
    let mut request = subscribe;
    request["baseline_checkpoint"] = json!(forged.to_string());
    assert_eq!(call(&mut next,"forged","event.subscribe",request.clone()).await["error"]["message"], "RESET_REQUIRED");
    request["baseline_checkpoint"] = json!(cp);
    let resumed = call(&mut next,"resumed","event.subscribe",request).await;
    assert_eq!(resumed["result"], accepted["result"]);
    let first_resumed = recv(&mut next).await;
    assert_eq!(first_resumed["params"]["chunk_index"], "1");
    already_received.extend(first_resumed["params"]["timeline"].as_array().unwrap().iter().cloned());
    already_received.extend(baseline_until_synced(&mut next).await.0);
    assert_eq!(already_received.iter().map(|e| e["data"]["i"].as_u64().unwrap()).collect::<Vec<_>>(), (0..90).collect::<Vec<_>>());
    let live = recv(&mut next).await;
    assert_eq!(live["method"], "event");
    assert_eq!(live["params"]["data"]["i"], 90);
    assert_eq!(recv(&mut next).await["method"], "subscription.watermark");
    drop(next);
    running.stop().await;
}

async fn closed_code(ws: &mut Ws) -> u16 {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(7), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Close(Some(c)) = m {
            return u16::from(c.code);
        }
    }
}

#[tokio::test]
async fn websocket_live_delta_opt_in_resumes_with_fresh_snapshot() {
    use harness_types::events::{LiveBlockDelta, LIVE_BLOCK_DELTA_V1};

    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut old = running.connect(Some(&f.token), None, true).await.unwrap();
    let mut current = running.connect(Some(&f.token), None, true).await.unwrap();
    assert!(initialize(&mut old).await["error"].is_null());
    async fn opt_in(ws: &mut Ws) {
        let init = call(ws, "init", "initialize", json!({
            "client":{"name":"test","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},
            "features":[LIVE_BLOCK_DELTA_V1],"client_instance_id":"test"
        })).await;
        assert_eq!(init["result"]["capabilities"][LIVE_BLOCK_DELTA_V1], true);
    }
    opt_in(&mut current).await;
    live(&f, "1", "before");
    let mut cursor = Value::Null;
    for ws in [&mut old, &mut current] {
        let accepted = call(ws, "sub", "event.subscribe", json!({
            "session_ids":["s-a"],"include_global":true,"mode":"baseline"
        })).await;
        assert!(accepted["result"].is_object());
        let baseline = recv(ws).await;
        assert_eq!(baseline["method"], "subscription.snapshot");
        assert_eq!(baseline["params"]["live_blocks"][0]["text"], "before");
        let synced = recv(ws).await;
        assert_eq!(synced["method"], "subscription.synced");
        cursor = synced["params"].clone();
    }
    live(&f, "3", "before disconnect");
    let full = recv(&mut old).await;
    assert_eq!(full["method"], "stream.snapshot");
    assert_eq!(full["params"]["text"], "before disconnect");
    let delta = recv(&mut current).await;
    assert_eq!(delta["method"], "stream.delta");
    assert_eq!(delta["params"]["base_rev"], "1");
    assert_eq!(delta["params"]["rev"], "3");
    assert_eq!(delta["params"]["text"], json!({"append":" disconnect"}));
    drop(current);
    drop(old);

    live(&f, "5", "recovered");
    let mut resumed = running.connect(Some(&f.token), None, true).await.unwrap();
    opt_in(&mut resumed).await;
    let accepted = call(&mut resumed, "resume", "event.subscribe", json!({
        "session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":cursor.clone(),
    })).await;
    assert!(accepted["result"].is_object());
    let snapshot = recv(&mut resumed).await;
    assert_eq!(snapshot["method"], "stream.snapshot");
    let mut block: LiveBlock = serde_json::from_value(snapshot["params"].clone()).unwrap();
    assert_eq!(block.rev, "5");
    assert_eq!(block.text, "recovered");
    assert_eq!(recv(&mut resumed).await["method"], "subscription.synced");

    live(&f, "6", "changed");
    let next = recv(&mut resumed).await;
    assert_eq!(next["method"], "stream.delta");
    assert_eq!(next["params"]["base_rev"], "5");
    assert_eq!(next["params"]["text"], json!({"replace":"changed"}));
    let change: LiveBlockDelta = serde_json::from_value(next["params"].clone()).unwrap();
    assert!(block.apply_delta(change.clone()));
    assert!(!block.apply_delta(change));
    assert_eq!(block.text, "changed");

    cursor["log_epoch"] = json!("stale-epoch");
    let invalid = call(&mut resumed, "invalid", "event.subscribe", json!({
        "session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":cursor,
    })).await;
    assert_eq!(invalid["error"]["code"], -32011);
    let accepted = call(&mut resumed, "reset", "event.subscribe", json!({
        "session_ids":["s-a"],"include_global":true,"mode":"baseline",
    })).await;
    assert!(accepted["result"].is_object());
    let reset = recv(&mut resumed).await;
    assert_eq!(reset["method"], "subscription.snapshot");
    assert_eq!(reset["params"]["live_blocks"][0]["text"], "changed");
    assert_eq!(recv(&mut resumed).await["method"], "subscription.synced");
    drop(resumed);
    running.stop().await;
}

#[tokio::test]
async fn websocket_preupgrade_checks_reject_loopback_without_token_and_browser_bearer() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    for (token, origin, protocol) in [
        (None, None, true),
        (Some(f.token.as_str()), Some("http://evil.example"), true),
        (Some(f.token.as_str()), Some("http://127.0.0.1:8787"), true),
        (Some(f.token.as_str()), None, false),
    ] {
        assert!(running.connect(token, origin, protocol).await.is_err());
    }
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    assert_eq!(initialize(&mut ws).await["result"]["protocol"]["major"], 1);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_revoke_closes_existing_connection_and_blocks_reconnect() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut a = running.connect(Some(&token), None, true).await.unwrap();
    let mut b = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut a).await;
    initialize(&mut b).await;
    f.server
        .auth
        .revoke(&f.admin, &child.id, auth::now_ms())
        .unwrap();
    assert_eq!(closed_code(&mut a).await, CLOSE_UNAUTHENTICATED);
    assert_eq!(closed_code(&mut b).await, CLOSE_UNAUTHENTICATED);
    assert!(running.connect(Some(&token), None, true).await.is_err());
    drop(a);
    drop(b);
    running.stop().await;
}
#[tokio::test]
async fn websocket_initialize_timeout_and_invalid_wire_contract() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    assert_eq!(
        call(&mut ws, "early", "device.list", json!({})).await["error"]["code"],
        -32600
    );
    assert_eq!(call(&mut ws,"bad-version","initialize",json!({"client":{"name":"t","version":"1"},"protocol":{"major":2,"min_minor":0,"max_minor":0},"client_instance_id":"x"})).await["error"]["code"],-32003);
    assert_eq!(closed_code(&mut ws).await, CLOSE_PROTOCOL);
    drop(ws);
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    for (wire, code) in [
        ("[{}]", -32600),
        ("{", -32700),
        (
            r#"{"jsonrpc":"2.0","method":"device.revoke","params":{}}"#,
            -32600,
        ),
        (r#"{"jsonrpc":"2.0","id":7,"method":"device.list"}"#, -32600),
    ] {
        ws.send(Message::text(wire)).await.unwrap();
        assert_eq!(recv(&mut ws).await["error"]["code"], code);
    }
    assert_eq!(
        call(&mut ws, "unknown", "not.a.method", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(initialize(&mut ws).await["error"]["code"], -32600);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_subscribe_acceptance_before_replay_and_scope_denial() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "in progress");
    let (reader, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    assert_eq!(
        call(&mut ws, "denied", "device.list", json!({})).await["error"]["code"],
        -32002
    );
    let acceptance = call(
        &mut ws,
        "sub",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}),
    )
    .await;
    assert!(acceptance.get("result").is_some());
    assert_eq!(recv(&mut ws).await["method"], "subscription.snapshot");
    assert_eq!(recv(&mut ws).await["method"], "subscription.synced");
    f.append("s-a", "message.finalized", json!({"message_id":"m-a"}));
    assert_eq!(recv(&mut ws).await["params"]["type"], "message.finalized");
    assert_eq!(recv(&mut ws).await["method"], "subscription.watermark");
    f.server
        .auth
        .revoke(&f.admin, &reader.id, auth::now_ms())
        .unwrap();
    assert_eq!(closed_code(&mut ws).await, CLOSE_UNAUTHENTICATED);
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_device_mutations_dedupe_conflict_and_restart_tombstone() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let params = json!({"command":{"id":"same","created_at_ms":auth::now_ms()},"scopes":["read"],"ttl_seconds":300});
    let first = call(&mut ws, "p1", "device.pair.create", params.clone()).await;
    assert!(first["result"]["code"].is_string());
    assert_eq!(
        call(&mut ws, "p2", "device.pair.create", params.clone()).await["result"],
        first["result"]
    );
    let mut conflict = params.clone();
    conflict["scopes"] = json!(["send"]);
    assert_eq!(
        call(&mut ws, "p3", "device.pair.create", conflict).await["error"]["code"],
        -32009
    );
    let expired =
        json!({"command":{"id":"old","created_at_ms":0},"scopes":["read"],"ttl_seconds":300});
    assert_eq!(
        call(&mut ws, "old", "device.pair.create", expired).await["error"]["code"],
        -32010
    );
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
    let mut restarted = f.server.clone();
    restarted.rpc = Arc::new(harness_server::rpc::RpcService::new());
    let ff = Fixture {
        server: restarted,
        token: f.token.clone(),
        admin: f.admin.clone(),
        _dir: tempfile::tempdir().unwrap(),
    };
    let running = Running::start(&ff).await;
    let mut ws = running.connect(Some(&ff.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    assert_eq!(
        call(&mut ws, "restart", "device.pair.create", params).await["error"]["code"],
        -32010
    );
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
#[test]
fn pairing_scope_reduction_and_revision_invalidate_old_grants() {
    let f = Fixture::new();
    let (manager, token) = f.child(vec![
        DeviceScope::Manage,
        DeviceScope::Read,
        DeviceScope::Exec,
    ]);
    let (code, _) = f
        .server
        .auth
        .create_pair(&manager, vec![DeviceScope::Exec], 300, 1000)
        .unwrap();
    let id = manager.id.clone();
    f.server.auth.store.write_with(move |tx,_|{tx.execute("UPDATE device SET scopes_json='[\"manage\",\"read\"]',auth_revision=auth_revision+1 WHERE id=?1",[id])?;Ok(())}).unwrap();
    assert!(f.server.auth.current(&manager, 1000).is_err());
    let refreshed = f.server.auth.by_token(&token, 1000).unwrap();
    assert!(!refreshed.scopes.contains(&DeviceScope::Exec));
    assert!(f
        .server
        .auth
        .consume(&code, "no longer granted", "native", false, 1001)
        .is_err());
    assert!(f
        .server
        .auth
        .create_pair(&f.admin, vec![DeviceScope::Read], 1, i64::MAX)
        .is_err());
}
#[test]
fn replay_retention_of_entire_log_preserves_high_water_mark() {
    let f = Fixture::new();
    f.append("s-a", "input.enqueued", json!({}));
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM event", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        err_code(f.server.dispatcher.begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 0)))
        )),
        -32012
    );
    let mut r = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            f.request("resume", Some(f.cursor(&b.subscription.key, 1))),
        )
        .unwrap();
    assert_eq!(r.acceptance["cut_gseq"], "1");
    let next = f.append("s-a", "input.enqueued", json!({}));
    assert_eq!(next, 2);
    assert_eq!(
        event_gseq(&f.server.dispatcher.poll(&mut r.subscription).unwrap()),
        vec![2]
    );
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
        assert_eq!(
            f.server
                .clone()
                .router()
                .oneshot(req)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}
#[tokio::test]
async fn device_mutation_and_dedupe_rollback_atomically_on_storage_failure() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    f.server.auth.store.write_with(|tx,_|{tx.execute_batch("CREATE TEMP TRIGGER deny_command BEFORE INSERT ON command_dedupe BEGIN SELECT RAISE(ABORT,'injected failure'); END;")?;Ok(())}).unwrap();
    let pair = json!({"command":{"id":"atomic-pair","created_at_ms":auth::now_ms()},"scopes":["read"],"ttl_seconds":300});
    assert_eq!(
        call(&mut ws, "pair", "device.pair.create", pair.clone()).await["error"]["code"],
        -32603
    );
    let count: i64 = f
        .server
        .auth
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM pair_code WHERE consumed_at_ms IS NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(count, 0);
    let revoke = json!({"command":{"id":"atomic-revoke","created_at_ms":auth::now_ms()},"device_id":child.id});
    assert_eq!(
        call(&mut ws, "revoke", "device.revoke", revoke.clone()).await["error"]["code"],
        -32603
    );
    assert!(f.server.auth.by_token(&token, auth::now_ms()).is_ok());
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER deny_command;")?;
            Ok(())
        })
        .unwrap();
    let accepted = call(&mut ws, "pair-retry", "device.pair.create", pair).await;
    let code = accepted["result"]["code"].as_str().unwrap();
    f.server.auth.store.flush().unwrap();
    for name in ["database.sqlite", "database.sqlite-wal"] {
        if let Ok(bytes) = std::fs::read(f.server.auth.store.root_dir().join(name)) {
            assert!(!bytes.windows(code.len()).any(|w| w == code.as_bytes()));
        }
    }
    assert_eq!(
        call(&mut ws, "revoke-retry", "device.revoke", revoke.clone()).await["result"],
        json!({"revoked":true})
    );
    let revision: i64 = f
        .server
        .auth
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT auth_revision FROM device WHERE id=?1",
                [&child.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        call(&mut ws, "revoke-repeat", "device.revoke", revoke).await["result"],
        json!({"revoked":true})
    );
    assert_eq!(
        f.server
            .auth
            .store
            .read_with(|c| Ok(c.query_row(
                "SELECT auth_revision FROM device WHERE id=?1",
                [&child.id],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
        revision
    );
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_browser_cookie_logout_closes_ws() {
    let f = Fixture::new();
    let origin = "http://127.0.0.1:8787";
    let (_, h, _) = f
        .http(
            "POST",
            "/auth/pair/consume",
            Some(origin),
            None,
            None,
            json!({"code_or_token":f.token,"label":"browser","client_kind":"web"}),
        )
        .await;
    let cookie = h["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let running = Running::start(&f).await;
    let mut req = running.url.clone().into_client_request().unwrap();
    req.headers_mut()
        .insert("host", "127.0.0.1:8787".parse().unwrap());
    req.headers_mut().insert("origin", origin.parse().unwrap());
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    initialize(&mut ws).await;
    let (_, _, s) = f
        .http(
            "GET",
            "/auth/session",
            Some(origin),
            Some(&cookie),
            None,
            Value::Null,
        )
        .await;
    assert_eq!(
        f.http(
            "POST",
            "/auth/logout",
            Some(origin),
            Some(&cookie),
            s["csrf_token"].as_str(),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(closed_code(&mut ws).await, CLOSE_UNAUTHENTICATED);
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_failed_device_lookup_asks_for_a_reconnect() {
    let f = Fixture::new();
    let (_, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    // The device is still valid; only the lookup fails, as it can while a hot switch closes the store.
    let rename = |from: &'static str, to: &'static str| {
        f.server.auth.store
            .write_with(move |tx, _| {
                tx.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))?;
                Ok(())
            })
            .unwrap();
    };
    rename("device", "device_away");
    assert_eq!(closed_code(&mut ws).await, CLOSE_RESET);
    rename("device_away", "device");
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_revoke_during_large_replay_interrupts_delivery() {
    let f = Fixture::new();
    let (reader, token) = f.child(vec![DeviceScope::Read]);
    let payload = json!({"text":"x".repeat(16*1024)});
    for _ in 0..180 {
        f.append("s-a", "message.checkpoint", payload.clone());
    }
    let b = f
        .server
        .dispatcher
        .begin(&reader, f.request("baseline", None))
        .unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let accepted=call(&mut ws,"resume","event.subscribe",json!({"session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":f.cursor(&b.subscription.key,0)})).await;
    assert!(accepted["result"].is_object());
    f.server
        .auth
        .revoke(&f.admin, &reader.id, auth::now_ms())
        .unwrap();
    assert_eq!(closed_code(&mut ws).await, CLOSE_UNAUTHENTICATED);
    drop(ws);
    running.stop().await;
}
#[tokio::test]
async fn websocket_frame_limits_secret_handshake_and_send_not_exec() {
    let f = Fixture::new();
    let (_, token) = f.child(vec![DeviceScope::Send]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    let mut init = json!({"client":{"name":"t","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"client_instance_id":"t","token":token});
    assert_eq!(
        call(&mut ws, "secret", "initialize", init.clone()).await["error"]["code"],
        -32602
    );
    init.as_object_mut().unwrap().remove("token");
    assert!(call(&mut ws, "init", "initialize", init).await["result"].is_object());
    assert_eq!(
        call(&mut ws, "exec", "daemon.control", json!({"action":"start"})).await["error"]["code"],
        -32002
    );
    assert_eq!(
        call(
            &mut ws,
            "send",
            "turn.send",
            json!({"features":{"enable_rationale":false}})
        )
        .await["error"]["code"],
        -32007
    );
    // 恰好一 MiB 的合法帧可解析；超一字节拒绝 / Exactly one MiB parses; one byte over is refused.
    let base =
        json!({"jsonrpc":"2.0","id":"limit","method":"unknown","params":{"pad":""}}).to_string();
    let exact = base.replacen(
        "\"pad\":\"\"",
        &format!("\"pad\":\"{}\"", "x".repeat(1024 * 1024 - base.len())),
        1,
    );
    assert_eq!(exact.len(), 1024 * 1024);
    ws.send(Message::text(exact)).await.unwrap();
    assert_eq!(recv(&mut ws).await["error"]["code"], -32601);
    ws.send(Message::Binary(vec![0; 1024 * 1024 + 1].into()))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap();
    drop(ws);
    running.stop().await;
}

// 大夹具只占一次写事务，避免测试被 fsync 主导 / Bulk fixtures use one writer transaction rather than fsync per event.
fn history(f: &Fixture, stream: &str, count: usize, bytes: usize) {
    let stream = stream.to_owned();
    let text = "x".repeat(bytes);
    let prefix = auth::random_secret().unwrap();
    f.server.auth.store.write_with(move |tx,_| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,'session')",[&stream])?;
        let start:i64=tx.query_row("SELECT last_seq FROM stream WHERE id=?1",[&stream],|r|r.get(0))?;
        let mut q=tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,?2,?3,'message.checkpoint',1,1000,?4)")?;
        for i in 0..count {q.execute((format!("{prefix}-{i}"),&stream,start+i as i64+1,json!({"text":text,"index":i}).to_string()))?;}
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1",(&stream,start+count as i64))?;Ok(())
    }).unwrap();
}
fn bounded_batch(sub: &harness_server::replay::Subscription, messages: &[Value]) {
    use harness_server::replay::{BATCH_BYTES, PAGE_BYTES};
    let bytes: usize = messages.iter().map(|m| m.to_string().len()).sum();
    assert!(bytes <= BATCH_BYTES);
    assert!(sub.metrics.peak_page_bytes <= PAGE_BYTES);
    assert!(sub.metrics.peak_batch_bytes <= BATCH_BYTES);
}
#[test]
fn unrelated_history_empty_and_latest_subscriptions_do_not_read_event_bodies() {
    let f = Fixture::new();
    history(&f, "unrelated", 2048, 8 * 1024);
    history(&f, "s-a", 80, 16 * 1024);
    let empty = Subscribe {
        session_ids: vec![],
        include_global: false,
        mode: "baseline".into(),
        cursor: None,
    };
    let b = f.server.dispatcher.begin(&f.admin, empty).unwrap();
    assert_eq!(b.subscription.metrics.rows_read, 0);
    assert_eq!(b.subscription.metrics.decoded_bytes, 0);
    assert!(!b.subscription.replay_pending());
    bounded_batch(&b.subscription, &b.notifications);
    let mut latest = f.request(
        "resume",
        Some(
            f.cursor(
                &f.server
                    .dispatcher
                    .begin(&f.admin, f.request("baseline", None))
                    .unwrap()
                    .subscription
                    .key,
                2128,
            ),
        ),
    );
    let r = f.server.dispatcher.begin(&f.admin, latest.clone()).unwrap();
    assert_eq!(r.subscription.metrics.rows_read, 0);
    assert_eq!(r.subscription.metrics.decoded_bytes, 0);
    assert_eq!(r.notifications.len(), 1);
    bounded_batch(&r.subscription, &r.notifications);
    // 校验游标失败必须早于正文预算判断 / Cursor validation must fail before any body budget check.
    history(&f, "s-a", 1, 1024 * 1024);
    latest.cursor.as_mut().unwrap().gseq = "2130".into();
    assert_eq!(
        err_code(f.server.dispatcher.begin(&f.admin, latest)),
        -32013
    );
}
// 真实 WS 方法识别、read scope 和分块上限 / Real WebSocket method recognition, read scope and chunk limit.
#[tokio::test]
async fn w17_r1_message_content_rpc_is_advertised_and_readable() {
    let f=Fixture::new();let text="x".repeat(300*1024);
    let blob=f.server.auth.store.put_blob(text.as_bytes(),"text/plain").unwrap();
    f.append("s-a","message.finalized",json!({"message_id":"wire-large","role":"user","content_ref":blob,"complete":true}));
    let (_,token)=f.child(vec![DeviceScope::Read]);let running=Running::start(&f).await;
    let mut ws=running.connect(Some(&token),None,true).await.unwrap();
    let init=initialize(&mut ws).await;
    assert!(init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|v|v=="message.content"));
    let result=call(&mut ws,"content","message.content",json!({"session_id":"s-a","message_id":"wire-large","limit":1000000})).await;
    assert!(result["error"].is_null(),"{result}");
    assert_eq!(result["result"]["text"].as_str().unwrap().len(),32768);
    assert_eq!(result["result"]["next_offset"],32768);
    let missing=call(&mut ws,"foreign","message.content",json!({"session_id":"other","message_id":"wire-large"})).await;
    assert_eq!(missing["error"]["code"],-32004);
    ws.close(None).await.unwrap();drop(ws);running.stop().await;
}

// 投影后分页：多条普通 Blob 不能挤爆一页，300 KiB 单正文仍可推进 / Page expanded blobs and advance past a 300 KiB body.
#[test]
fn w17_r1_expanded_blobs_page_and_oversized_body_remains_readable() {
    let f = Fixture::new();
    let texts = vec!["a".repeat(130 * 1024), "b".repeat(130 * 1024), "界".repeat(110 * 1024)];
    for (i,text) in texts.iter().enumerate() {
        let message = json!({"id":format!("large-{i}"),"seq":i+1,"role":"user","blocks":[{"type":"text","text":text}],
            "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
        let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(),"application/json").unwrap();
        f.append("s-a","message.finalized",json!({"message_id":format!("large-{i}"),"role":"user","content_ref":blob,"complete":true}));
    }
    let plain="plain-body".repeat(40 * 1024);
    let blob=f.server.auth.store.put_blob(plain.as_bytes(),"text/plain").unwrap();
    f.append("s-a","message.finalized",json!({"message_id":"plain-large","role":"assistant","content_ref":blob,"text":plain,"complete":false}));
    f.append("s-a","provider.warning",json!({"message":"after oversized text"}));
    for mode in ["baseline","resume"] {
        let key=f.server.dispatcher.begin(&f.admin,f.request("baseline",None)).unwrap().subscription.key;
        let cursor = if mode=="resume" {Some(f.cursor(&key,0))} else {None};
        let begin = f.server.dispatcher.begin(&f.admin,f.request(mode,cursor)).unwrap();
        let mut sub = begin.subscription; let mut all = begin.notifications;
        bounded_batch(&sub,&all);
        let mut polls=0;
        while sub.replay_pending() { let batch=f.server.dispatcher.poll(&mut sub).unwrap(); bounded_batch(&sub,&batch); all.extend(batch); polls+=1; assert!(polls<20); }
        assert_eq!(sub.through,5);
        let events: Vec<Value> = all.iter().flat_map(|v| {
            if v["method"]=="event" {vec![v["params"].clone()]} else {v["params"]["timeline"].as_array().cloned().unwrap_or_default()}
        }).collect();
        assert_eq!(events.len(),5);
        assert_eq!(events[0]["data"]["text"],texts[0]);
        assert_eq!(events[1]["data"]["text"],texts[1]);
        assert_eq!(events[2]["data"]["content_deferred"],true);
        assert_eq!(events[3]["data"]["content_deferred"],true);
        assert_eq!(events[4]["type"],"provider.warning");
        assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    }
    let mut offset=0; let mut restored=String::new();
    loop {
        let result=f.server.dispatcher.message_content(json!({"session_id":"s-a","message_id":"large-2","offset":offset})).unwrap();
        assert!(result.to_string().len()<256*1024);
        restored.push_str(result["text"].as_str().unwrap());
        if result["next_offset"].is_null() {break;} offset=result["next_offset"].as_u64().unwrap();
    }
    assert_eq!(restored,texts[2]);
    assert!(f.server.dispatcher.message_content(json!({"session_id":"other","message_id":"large-2"})).is_err());
}

// 超长思考不能让在线、冷回放和历史页报 BUDGET_EXHAUSTED / Long reasoning must not exhaust live, replay or history budgets.
#[test]
fn oversized_reasoning_is_deferred_and_fully_readable() {
    let f = Fixture::new();
    let thinking = "思".repeat(320 * 1024);
    let long_text = "答".repeat(120 * 1024);
    let key=f.server.dispatcher.begin(&f.admin,f.request("baseline",None)).unwrap().subscription.key;
    let mut live=f.server.dispatcher.begin(&f.admin,f.request("resume",Some(f.cursor(&key,0)))).unwrap().subscription;
    while live.replay_pending() { f.server.dispatcher.poll(&mut live).unwrap(); }
    for (id,text) in [("short","可见回答"),("both",long_text.as_str())] {
        let message = json!({"id":id,"seq":1,"role":"assistant","blocks":[{"type":"reasoning","text":thinking},{"type":"text","text":text}],
            "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
        let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(),"application/json").unwrap();
        f.append("s-a","message.finalized",json!({"message_id":id,"role":"assistant","content_ref":blob,"complete":true}));
    }
    f.append("s-a","provider.warning",json!({"message":"after long reasoning"}));
    let check=|events:&[Value]| {
        let finals:Vec<_>=events.iter().filter(|e|e["type"]=="message.finalized").collect();
        assert_eq!(finals.len(),2);
        for e in &finals { assert_eq!(e["data"]["reasoning_deferred"],true); }
        assert_eq!(finals[0]["data"]["text"],"可见回答");
        assert_eq!(finals[1]["data"]["content_deferred"],true);
        assert_eq!(events.last().unwrap()["type"],"provider.warning");
    };
    let unpack=|all:&[Value]| -> Vec<Value> { all.iter().flat_map(|v| {
        if v["method"]=="event" {vec![v["params"].clone()]} else {v["params"]["timeline"].as_array().cloned().unwrap_or_default()}
    }).collect() };
    let mut online=Vec::new();
    loop { let batch=f.server.dispatcher.poll(&mut live).unwrap(); bounded_batch(&live,&batch); online.extend(batch); if !live.replay_pending() {break;} }
    check(&unpack(&online));
    let begin=f.server.dispatcher.begin(&f.admin,f.request("baseline",None)).unwrap();
    let mut sub=begin.subscription; let mut cold=begin.notifications;
    bounded_batch(&sub,&cold);
    let mut polls=0;
    while sub.replay_pending() { let batch=f.server.dispatcher.poll(&mut sub).unwrap(); bounded_batch(&sub,&batch); cold.extend(batch); polls+=1; assert!(polls<20); }
    check(&unpack(&cold));
    for (field,expected) in [("reasoning",&thinking),("text",&long_text)] {
        let mut offset=0; let mut restored=String::new();
        loop {
            let result=f.server.dispatcher.message_content(json!({"session_id":"s-a","message_id":"both","field":field,"offset":offset})).unwrap();
            restored.push_str(result["text"].as_str().unwrap());
            if result["next_offset"].is_null() {break;} offset=result["next_offset"].as_u64().unwrap();
        }
        assert_eq!(&restored,expected);
    }
    assert!(f.server.dispatcher.message_content(json!({"session_id":"s-a","message_id":"both","field":"native_items"})).is_err());
}

#[tokio::test]
async fn oversized_reasoning_history_page_stays_within_frame() {
    let f = Fixture::new();
    let message = json!({"id":"m","seq":1,"role":"assistant","blocks":[{"type":"reasoning","text":"思".repeat(320 * 1024)},{"type":"text","text":"可见回答"}],
        "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
    let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(),"application/json").unwrap();
    f.append("s-a","message.finalized",json!({"message_id":"m","role":"assistant","content_ref":blob,"complete":true}));
    let (_,token)=f.child(vec![DeviceScope::Read]);let running=Running::start(&f).await;
    let mut ws=running.connect(Some(&token),None,true).await.unwrap();
    initialize(&mut ws).await;
    for params in [json!({"session_id":"s-a"}),json!({"session_id":"s-a","recent":true})] {
        let result=call(&mut ws,"events","session.events",params).await;
        assert!(result["error"].is_null(),"{result}");
        let event=result["result"]["events"].as_array().unwrap().iter().find(|e|e["type"]=="message.finalized").unwrap();
        assert_eq!(event["data"]["reasoning_deferred"],true);
        assert_eq!(event["data"]["text"],"可见回答");
    }
    ws.close(None).await.unwrap();drop(ws);running.stop().await;
}

#[test]
fn filtered_pages_and_pending_messages_have_fixed_budgets() {
    use harness_server::replay::PAGE_ROWS;
    let f = Fixture::new();
    history(&f, "other", 256, 16 * 1024);
    history(&f, "s-a", 80, 16 * 1024);
    history(&f, "another", 256, 16 * 1024);
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let h = b.acceptance["cut_gseq"].clone();
    let mut sub = b.subscription;
    bounded_batch(&sub, &b.notifications);
    assert!(sub.metrics.rows_read <= PAGE_ROWS as u64);
    assert!(sub.replay_pending());
    let mut all = b.notifications;
    let mut pages = 1;
    while sub.replay_pending() {
        let messages = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &messages);
        all.extend(messages);
        pages += 1;
        assert!(pages < 20);
    }
    let seqs: Vec<_> = all
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap())
        .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap())
        .collect();
    assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
    assert_eq!(all.last().unwrap()["params"]["gseq"], h);
    assert!(sub.metrics.rows_read <= 80 + pages);
    assert!(sub.metrics.decoded_bytes < 2 * 1024 * 1024);
    let r = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("resume", Some(f.cursor(&sub.key, 256))))
        .unwrap();
    let mut resumed = r.subscription;
    let mut seen = event_gseq(&r.notifications);
    while resumed.replay_pending() {
        let m = f.server.dispatcher.poll(&mut resumed).unwrap();
        bounded_batch(&resumed, &m);
        seen.extend(event_gseq(&m));
    }
    assert_eq!(seen, (257..=336).collect::<Vec<_>>());
    assert!(resumed.metrics.rows_read < 100);
}
/// 行不合并时一页只用得上约一页的行；语句不能每页都按扫描上限取满再丢掉。
/// When rows do not merge a page uses about a page of rows; the statement must not fetch the
/// whole scan allowance for every page and throw it away.
#[test]
fn baseline_pages_fetch_about_what_they_deliver() {
    let f = Fixture::new();
    history(&f, "s-a", 600, 64);
    let b = f.server.dispatcher.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    let mut all = b.notifications;
    while sub.replay_pending() {
        all.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let seqs: Vec<_> = all
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap())
        .filter(|e| e["stream_id"] == "s-a")
        .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap())
        .collect();
    assert_eq!(seqs, (1..=600).collect::<Vec<_>>());
    assert!(sub.metrics.rows_read >= 600);
    assert!(
        sub.metrics.rows_requested <= 3 * sub.metrics.rows_read,
        "asked the statement for {} rows to deliver {}",
        sub.metrics.rows_requested,
        sub.metrics.rows_read
    );
}
#[tokio::test]
async fn websocket_bootstrap_payload_for_45_sessions() {
    use harness_server::runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService};
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};

    let mut f = Fixture::new();
    let registry = Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    for i in 0..12 {
        registry.register(ProviderEntry {
            id: format!("fixture-{i}"),
            kind: "anthropic".into(),
            base_url: "https://fixture.invalid".into(),
            models: (0..8).map(|m| format!("model-{i}-{m}")).collect(),
            has_key: false,
            provider: None,
        });
    }
    let runtime = Arc::new(
        RuntimeService::new(
            f.server.auth.store.clone(),
            f.server.dispatcher.clone(),
            registry,
            vec![TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fixture-0"),
                    model_id: "model-0-0".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            }],
        )
        .unwrap(),
    );
    let mut ids = Vec::new();
    for i in 0..45 {
        let id = runtime
            .session_create(
                &f.admin,
                json!({"title": format!("Slow link session {i}"), "workspace_id": "default",
            "command":{"id":format!("create-fixture-{i}"),"created_at_ms":auth::now_ms()}}),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        f.server
            .dispatcher
            .publish_session_listed(&id, &format!("Slow link session {i}"), auth::now_ms())
            .unwrap();
        history(&f, &id, 3, 11_500);
        if i >= 35 {
            f.server
                .auth
                .store
                .write_with({
                    let id = id.clone();
                    move |tx, _| {
                        tx.execute("UPDATE session SET state='archived' WHERE id=?1", [id])?;
                        Ok(())
                    }
                })
                .unwrap();
        }
        ids.push(id);
    }
    f.server = f.server.clone().with_runtime(runtime);
    let running = Running::start(&f).await;
    let mut totals = Vec::new();
    for legacy in [true, false] {
        let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
        let mut bytes = initialize(&mut ws).await.to_string().len();
        let mut frames = 1;
        let mut before_provider = None;
        let mut snapshots = 0;
        let mut directory_cut = Value::Null;
        let methods = if legacy {
            [
                "session.list",
                "event.subscribe",
                "provider.list",
                "tier.list",
            ]
        } else {
            [
                "provider.list",
                "tier.list",
                "session.list",
                "event.subscribe",
            ]
        };
        for method in methods {
            let params = if method == "event.subscribe" {
                let full = if legacy { &ids[..] } else { &ids[..1] };
                json!({"session_ids":full,"include_global":true,"mode":"baseline"})
            } else {
                json!({})
            };
            let reply = call(&mut ws, method, method, params).await;
            assert_eq!(reply["id"], method);
            assert!(reply.get("result").is_some(), "{method}: {reply}");
            bytes += reply.to_string().len();
            frames += 1;
            match method {
                "session.list" => {
                    let items = reply["result"]["items"].as_array().unwrap();
                    directory_cut = reply["result"]["directory_gseq"].clone();
                    assert_eq!(items.len(), 45);
                    assert_eq!(
                        items.iter().filter(|item| item["archived"] == true).count(),
                        10
                    );
                }
                "provider.list" => before_provider = Some(bytes),
                "event.subscribe" => loop {
                    let frame = recv(&mut ws).await;
                    let len = frame.to_string().len();
                    frames += 1;
                    bytes += len;
                    if frame["method"] == "subscription.synced" {
                        break;
                    }
                    assert_eq!(frame["method"], "subscription.snapshot");
                    snapshots += len;
                },
                _ => {}
            }
        }
        eprintln!("45-session bootstrap {}: {bytes} JSON bytes, {frames} frames, {snapshots} snapshot bytes, {} cumulative bytes at provider.list",
            if legacy { "before" } else { "after" }, before_provider.unwrap());
        totals.push(bytes);
        if !legacy {
            let gseq = f.append(&ids[1], "message.checkpoint", json!({"text":"background"}));
            let watermark = recv(&mut ws).await;
            assert_eq!(watermark["method"], "subscription.watermark");
            assert_eq!(watermark["params"]["gseq"], gseq.to_string());
            let directory = call(
                &mut ws,
                "delta",
                "session.list",
                json!({"after_gseq":directory_cut}),
            )
            .await;
            let changed = directory["result"]["items"].as_array().unwrap();
            assert_eq!(changed.len(), 1);
            assert_eq!(changed[0]["session_id"], ids[1]);
            assert_eq!(changed[0]["last_event_gseq"], gseq.to_string());
            assert!(changed[0].get("text").is_none());
        }
        drop(ws);
    }
    assert!(totals[0] > 1024 * 1024);
    assert!(totals[1] * 10 < totals[0]);
    running.stop().await;
}

#[tokio::test]
async fn websocket_bounded_history_pages_pin_the_cut_and_stay_below_frame_budget() {
    let f = Fixture::new();
    history(&f, "s-a", 10, 52 * 1024);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let mut after = json!("0");
    let mut seqs = Vec::new();
    let mut pages = 0;
    loop {
        let frame = call(&mut ws, "archive", "session.events",
            json!({"session_id":"s-a","after_seq":after,"before_seq":"11","limit":100,"bounded":true})).await;
        assert!(frame.to_string().len() < harness_types::rpc::MAX_WS_FRAME_BYTES);
        let result = &frame["result"];
        assert_eq!(result["through_seq"], if pages == 0 { "10" } else { "11" });
        pages += 1;
        if pages == 1 {
            history(&f, "s-a", 1, 52 * 1024);
        }
        seqs.extend(
            result["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["seq"].as_str().unwrap().parse::<u64>().unwrap()),
        );
        after = result["next_cursor"].clone();
        if after.is_null() {
            break;
        }
    }
    assert!(pages > 1);
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    drop(ws);
    running.stop().await;
}

// Shape socket writes rather than depending on platform TCP buffer sizes.
// Inject one 2.25s jitter spike mid-frame, then keep writing at 64 KiB/s.
#[tokio::test(start_paused = true)]
async fn websocket_slow_reader_receives_entire_baseline() {
    use std::{
        future::Future,
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
    use tokio::time::{sleep, Sleep};

    struct ShapedSocket {
        io: DuplexStream,
        sent: usize,
        next: Option<Pin<Box<Sleep>>>,
    }
    impl AsyncRead for ShapedSocket {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for ShapedSocket {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if let Some(delay) = &mut self.next {
                if delay.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.next = None;
            }
            let chunk = buf.len().min(4096);
            match Pin::new(&mut self.io).poll_write(cx, &buf[..chunk]) {
                Poll::Ready(Ok(n)) if n > 0 => {
                    let jitter = if self.sent < 8192 && self.sent + n >= 8192 {
                        2250
                    } else {
                        0
                    };
                    self.sent += n;
                    self.next = Some(Box::pin(sleep(Duration::from_micros(
                        n as u64 * 1_000_000 / 65536 + jitter * 1000,
                    ))));
                    Poll::Ready(Ok(n))
                }
                result => result,
            }
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_shutdown(cx)
        }
    }
    struct Once(Option<ShapedSocket>);
    impl axum::serve::Listener for Once {
        type Io = ShapedSocket;
        type Addr = ();
        async fn accept(&mut self) -> (Self::Io, ()) {
            match self.0.take() {
                Some(io) => (io, ()),
                None => std::future::pending().await,
            }
        }
        fn local_addr(&self) -> io::Result<()> {
            Ok(())
        }
    }

    let f = Fixture::new();
    history(&f, "s-a", 80, 16 * 1024);
    let (client, server) = tokio::io::duplex(8192);
    let shaped = ShapedSocket {
        io: server,
        sent: 0,
        next: None,
    };
    let router = f.server.clone().router();
    let serving = tokio::spawn(async move {
        axum::serve(Once(Some(shaped)), router).await.unwrap();
    });
    let mut request = "ws://127.0.0.1:8787/rpc".into_client_request().unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.token).parse().unwrap(),
    );
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::client_async(request, client)
        .await
        .unwrap();

    let mut sequence = Vec::new();
    let mut bytes = 0;
    let start = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(55), async {
        for (id, method, params) in [
            ("init", "initialize", json!({"client":{"name":"test","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"test"})),
            ("sub", "event.subscribe", json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"})),
        ] {
            ws.send(Message::text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())).await.unwrap();
            let reply = ws.next().await.unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap()["id"], id);
        }
        loop {
            let frame = ws.next().await.expect("slow reader disconnected before subscription.synced")
                .expect("slow reader transport failed before subscription.synced");
            let Message::Text(text) = frame else { panic!("slow reader received {frame:?} before subscription.synced"); };
            let message: Value = serde_json::from_str(&text).unwrap();
            bytes += text.len();
            if message["method"] == "subscription.synced" { break; }
            assert_eq!(message["method"], "subscription.snapshot");
            for event in message["params"]["timeline"].as_array().unwrap() {
                sequence.push(event["seq"].as_str().unwrap().parse::<u64>().unwrap());
            }
        }
        ws.send(Message::Ping(vec![42].into())).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::Pong(vec![42].into()));
    }).await.expect("slow reader did not finish within the test budget");
    assert!(bytes > 1024 * 1024);
    assert_eq!(sequence, (1..=80).collect::<Vec<_>>());
    eprintln!(
        "slow reader: received {bytes} JSON bytes, all {} events, {:?} simulated",
        sequence.len(),
        start.elapsed()
    );
    serving.abort();
}

#[tokio::test]
async fn websocket_request_burst_during_replay_is_backpressured_without_reset() {
    let f = Fixture::new();
    history(&f, "s-a", 100, 16 * 1024);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let accept = call(&mut ws, "subscribe", "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":false,"mode":"baseline"})).await;
    assert_eq!(accept["result"]["cut_gseq"], "100");
    for i in 0..128 {
        ws.send(Message::text(json!({"jsonrpc":"2.0","id":i.to_string(),"method":"device.list"}).to_string())).await.unwrap();
    }
    let mut synced = false;
    let mut replies = 0;
    while !synced || replies < 128 {
        let frame = recv(&mut ws).await;
        match frame["method"].as_str() {
            Some("subscription.synced") => synced = true,
            Some("subscription.snapshot") => {},
            _ => {
                assert_eq!(frame["id"], replies.to_string(), "{frame}");
                assert!(frame["result"].is_object(), "{frame}");
                replies += 1;
            }
        }
    }
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_large_baseline_chunks_sync_at_fixed_cut_then_deliver_concurrent_finalize() {
    let f = Fixture::new();
    history(&f, "s-a", 80, 16 * 1024);
    live(&f, "1", "at cut");
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let acceptance = call(
        &mut ws,
        "baseline",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}),
    )
    .await;
    assert_eq!(acceptance["result"]["cut_gseq"], "80");
    // 切点后立即提交；不能污染正在发送的快照 / Commit after the cut without contaminating the snapshot in flight.
    live(&f, "2", "completed later");
    let finalized = f
        .server
        .dispatcher
        .commit(|s| {
            Ok(append(
                s,
                "s-a",
                "message.finalized",
                json!({"message_id":"m-a"}),
            ))
        })
        .unwrap();
    let mut seqs = Vec::new();
    let mut chunks = 0;
    let mut total_bytes = 0;
    let mut live_revs = Vec::new();
    loop {
        let m = recv(&mut ws).await;
        let len = m.to_string().len();
        assert!(len <= harness_server::replay::BATCH_BYTES);
        total_bytes += len;
        if m["method"] == "subscription.synced" {
            assert_eq!(m["params"]["gseq"], "80");
            break;
        }
        assert_eq!(m["method"], "subscription.snapshot");
        assert_eq!(m["params"]["cut_gseq"], "80");
        assert_eq!(m["params"]["chunk_index"], chunks.to_string());
        chunks += 1;
        seqs.extend(
            m["params"]["timeline"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap()),
        );
        for b in m["params"]["live_blocks"].as_array().unwrap() {
            live_revs.push(b["rev"].clone());
        }
    }
    assert!(chunks > 1);
    assert!(total_bytes > 1024 * 1024);
    assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
    assert_eq!(live_revs, vec![json!("1")]);
    let next = recv(&mut ws).await;
    assert_eq!(next["method"], "event");
    assert_eq!(next["params"]["gseq"], finalized.to_string());
    assert_eq!(next["params"]["type"], "message.finalized");
    assert_eq!(recv(&mut ws).await["method"], "subscription.watermark");
    let response = call(&mut ws, "alive", "device.list", json!({})).await;
    assert_eq!(response["id"], "alive");
    assert!(response["result"].is_object());
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn baseline_gzip_v1_compresses_large_frames_and_preserves_legacy_clients() {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let f = Fixture::new();
    let sid = "s-a";
    let body = "Assistant response with markdown, tool output, and repeated context. ".repeat(48);
    for turn in 0..36 {
        f.append(sid, "message.part", json!({"message_id": format!("m-{turn}"), "kind": "text", "text": body}));
        f.append(sid, "message.finalized", json!({"message_id": format!("m-{turn}"), "role": "assistant", "text": body}));
    }
    let server = Running::start(&f).await;

    let mut legacy = server.connect(Some(&f.token), None, true).await.unwrap();
    let mut modern = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut legacy, &["timeline_window_v1", "baseline_resume_v1"]).await;
    replay_features(&mut modern, &["timeline_window_v1", "baseline_resume_v1", "baseline_gzip_v1"]).await;

    let sub = json!({"session_ids": [sid], "include_global": true, "mode": "baseline"});
    let legacy_acc = call(&mut legacy, "sub", "event.subscribe", sub.clone()).await;
    let modern_acc = call(&mut modern, "sub", "event.subscribe", sub).await;
    assert_eq!(legacy_acc["result"]["cut_gseq"], modern_acc["result"]["cut_gseq"]);

    let (legacy_frames, legacy_wire_bytes) = {
        let mut frames = Vec::new();
        let mut wire_bytes = 0usize;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), legacy.next())
                .await.unwrap().unwrap().unwrap();
            let Message::Text(text) = msg else {
                panic!("legacy client must only receive text frames, got {msg:?}");
            };
            wire_bytes += text.len();
            let val: Value = serde_json::from_str(&text).unwrap();
            let done = val["method"] == "subscription.synced";
            frames.push(val);
            if done { break; }
        }
        (frames, wire_bytes)
    };

    let (modern_frames, modern_wire_bytes, binary_count, text_count) = {
        let mut frames = Vec::new();
        let mut wire_bytes = 0usize;
        let mut binary_count = 0usize;
        let mut text_count = 0usize;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), modern.next())
                .await.unwrap().unwrap().unwrap();
            let val: Value = match msg {
                Message::Binary(bin) => {
                    binary_count += 1;
                    wire_bytes += bin.len();
                    let mut gz = GzDecoder::new(&bin[..]);
                    let mut out = String::new();
                    gz.read_to_string(&mut out).unwrap();
                    assert!(out.len() >= 2048, "small frame should not be gzipped: {} B", out.len());
                    serde_json::from_str(&out).unwrap()
                }
                Message::Text(text) => {
                    text_count += 1;
                    wire_bytes += text.len();
                    assert!(text.len() < 2048, "large frame should be gzipped: {} B", text.len());
                    serde_json::from_str(&text).unwrap()
                }
                other => panic!("unexpected frame: {other:?}"),
            };
            let done = val["method"] == "subscription.synced";
            frames.push(val);
            if done { break; }
        }
        (frames, wire_bytes, binary_count, text_count)
    };

    assert!(binary_count >= 1, "expected at least one gzipped binary replay frame");
    assert!(text_count >= 1, "expected small subscription.synced frame to remain plain text");
    assert_eq!(legacy_frames.len(), modern_frames.len());
    for (old, new) in legacy_frames.iter().zip(&modern_frames) {
        assert_eq!(old["method"], new["method"]);
        if old["method"] == "subscription.snapshot" {
            assert_eq!(old["params"]["timeline"], new["params"]["timeline"]);
            assert_eq!(old["params"]["cut_gseq"], new["params"]["cut_gseq"]);
        } else {
            assert_eq!(old["params"]["gseq"], new["params"]["gseq"]);
        }
    }
    let ratio = modern_wire_bytes as f64 / legacy_wire_bytes as f64;
    println!(
        "baseline_gzip_v1 replay: {legacy_wire_bytes} B plain -> {modern_wire_bytes} B gzip ({:.1}% of original, {binary_count} binary / {text_count} text frames)",
        ratio * 100.0
    );
    assert!(modern_wire_bytes * 2 < legacy_wire_bytes, "expected >50% compression");

    // Large RPC response should also be gzipped when baseline_gzip_v1 is negotiated.
    legacy.send(Message::text(json!({"jsonrpc":"2.0","id":"hist","method":"session.events","params":{"session_id":sid,"limit":100,"bounded":true}}).to_string())).await.unwrap();
    let legacy_rpc = tokio::time::timeout(Duration::from_secs(5), legacy.next()).await.unwrap().unwrap().unwrap();
    let Message::Text(legacy_rpc_text) = legacy_rpc else { panic!("expected text RPC response"); };

    modern.send(Message::text(json!({"jsonrpc":"2.0","id":"hist","method":"session.events","params":{"session_id":sid,"limit":100,"bounded":true}}).to_string())).await.unwrap();
    let modern_rpc = tokio::time::timeout(Duration::from_secs(5), modern.next()).await.unwrap().unwrap().unwrap();
    let Message::Binary(modern_rpc_bin) = modern_rpc else { panic!("expected gzipped binary RPC response"); };
    let mut gz = GzDecoder::new(&modern_rpc_bin[..]);
    let mut modern_rpc_text = String::new();
    gz.read_to_string(&mut modern_rpc_text).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&legacy_rpc_text).unwrap(),
        serde_json::from_str::<Value>(&modern_rpc_text).unwrap()
    );
    assert!(modern_rpc_bin.len() * 2 < legacy_rpc_text.len());

    drop(legacy);
    drop(modern);
    server.stop().await;
}

#[test]
fn live_snapshots_are_frozen_and_split_across_bounded_chunks() {
    let f = Fixture::new();
    for i in 0..6 {
        f.server
            .dispatcher
            .set_live(LiveBlock { reasoning: String::new(),
                session_id: "s-a".into(),
                message_id: format!("m-{i}"),
                rev: "1".into(),
                text: "l".repeat(100 * 1024),
                thinking_tokens: None,
                updated_at_ms: None,
            })
            .unwrap();
    }
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let mut sub = b.subscription;
    assert!(sub.replay_pending());
    let mut messages = b.notifications;
    f.server
        .dispatcher
        .set_live(LiveBlock { reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-0".into(),
            rev: "2".into(),
            text: "changed".into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .unwrap();
    while sub.replay_pending() {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &batch);
        messages.extend(batch);
    }
    let blocks: Vec<_> = messages
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["live_blocks"].as_array().unwrap())
        .collect();
    assert_eq!(blocks.len(), 6);
    assert!(blocks.iter().all(|b| b["rev"] == "1"));
    let changes = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["params"]["rev"], "2");
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
}
#[tokio::test]
async fn ping_flood_without_reading_cannot_prevent_revocation_shutdown() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    assert_eq!(f.server.auth.connection_count(&child), 1);
    let (mut sink, reader) = ws.split();
    let (ready, ready_rx) = tokio::sync::oneshot::channel();
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    // 保留 reader 但绝不读取；控制帧输出最终受客户端接收窗口背压 / Keep reader alive but never read: control output eventually hits receive-window backpressure.
    let writer = tokio::spawn(async move {
        let mut ready = Some(ready);
        for i in 0..100_000 {
            let sent = tokio::select! {_=&mut stopped=>break,result=sink.send(Message::Ping(vec![7;125].into()))=>result};
            if sent.is_err() {
                break;
            }
            if i == 256 {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(f.server.auth.connection_count(&child), 1);
    f.server
        .auth
        .revoke(&f.admin, &child.id, auth::now_ms())
        .unwrap();
    let shutdown = tokio::time::timeout(Duration::from_secs(4), async {
        let mut timer = tokio::time::interval(Duration::from_millis(20));
        while f.server.auth.connection_count(&child) != 0 {
            timer.tick().await;
        }
    })
    .await;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .unwrap()
        .unwrap();
    drop(reader);
    assert!(
        shutdown.is_ok(),
        "server kept a revoked no-read Ping connection alive"
    );
    assert!(running.connect(Some(&token), None, true).await.is_err());
    running.stop().await;
}
#[tokio::test]
async fn originless_session_get_requires_browser_same_origin_evidence_and_cookie_only() {
    let f = Fixture::new();
    let cookie = format!("{COOKIE_NAME}={}", f.token);
    let cases = [
        (Some("same-origin"), None, None, StatusCode::OK),
        (
            None,
            Some("http://127.0.0.1:8787/panel?x=1"),
            None,
            StatusCode::OK,
        ),
        (
            None,
            Some("https://tunnel.example:443/panel"),
            None,
            StatusCode::OK,
        ),
        (None, None, None, StatusCode::FORBIDDEN),
        (Some("cross-site"), None, None, StatusCode::FORBIDDEN),
        (Some("same-site"), None, None, StatusCode::FORBIDDEN),
        (Some("none"), None, None, StatusCode::FORBIDDEN),
        (
            Some("cross-site"),
            Some("http://127.0.0.1:8787/panel"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            None,
            Some("http://127.0.0.1:8788/panel"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            None,
            Some("https://127.0.0.1:8787/panel"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            None,
            Some("http://127.0.0.1.evil:8787/panel"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (None, Some("/panel"), None, StatusCode::FORBIDDEN),
        (
            Some("same-origin"),
            None,
            Some("null"),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (site, referer, origin, status) in cases {
        let mut req = Request::builder()
            .uri("/auth/session")
            .header("host", "127.0.0.1:8787")
            .header("cookie", &cookie);
        if let Some(site) = site {
            req = req.header("sec-fetch-site", site);
        }
        if let Some(r) = referer {
            req = req.header("referer", r);
        }
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let res = f
            .server
            .clone()
            .router()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            status,
            "site={site:?}, referer={referer:?}, origin={origin:?}"
        );
        if status == StatusCode::OK {
            let b = res.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&b).unwrap();
            assert!(v["csrf_token"].is_string());
            assert!(v.get("token").is_none());
        }
    }
    for (host, cookie, bearer, expected) in [
        (
            "bad.example",
            Some(cookie.as_str()),
            false,
            StatusCode::FORBIDDEN,
        ),
        ("127.0.0.1:8787", None, false, StatusCode::UNAUTHORIZED),
        (
            "127.0.0.1:8787",
            Some(cookie.as_str()),
            true,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let mut req = Request::builder()
            .uri("/auth/session")
            .header("host", host)
            .header("sec-fetch-site", "same-origin");
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        if bearer {
            req = req.header("authorization", format!("Bearer {}", f.token));
        }
        assert_eq!(
            f.server
                .clone()
                .router()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let mut headers = f.headers(None, false);
    headers.insert("cookie", cookie.parse().unwrap());
    headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
    assert_eq!(
        err_code(f.server.auth.authenticate(&headers, None, Ingress { lan: false }, auth::now_ms())),
        -32001
    );
    let req = Request::builder()
        .uri("/auth/session")
        .header("host", "127.0.0.1:8787")
        .header("cookie", cookie)
        .header("sec-fetch-site", "same-origin")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        f.server
            .clone()
            .router()
            .oneshot(req)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[test]
fn tail_pages_hold_watermark_until_all_events_and_fail_closed_for_single_oversized_row() {
    let f = Fixture::new();
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    let mut sub = b.subscription;
    history(&f, "s-a", 80, 16 * 1024);
    let mut all = Vec::new();
    let first = f.server.dispatcher.poll(&mut sub).unwrap();
    assert!(!first
        .iter()
        .any(|v| v["method"] == "subscription.watermark"));
    assert_eq!(sub.through, 0);
    bounded_batch(&sub, &first);
    all.extend(first);
    while sub.replay_pending() {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &batch);
        all.extend(batch);
    }
    assert_eq!(event_gseq(&all), (1..=80).collect::<Vec<_>>());
    assert_eq!(all.last().unwrap()["method"], "subscription.watermark");
    assert_eq!(sub.through, 80);
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    history(&f, "s-a", 1, 300 * 1024);
    assert_eq!(err_code(f.server.dispatcher.poll(&mut sub)), -32008);
}
#[test]
fn exact_row_limit_with_later_unrelated_event_still_marks_final_baseline_chunk_complete() {
    let f = Fixture::new();
    history(&f, "s-a", harness_server::replay::PAGE_ROWS, 0);
    history(&f, "other", 1, 0);
    let b = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    assert_eq!(b.notifications[0]["params"]["complete"], false);
    assert!(b.subscription.replay_pending());
    let mut sub = b.subscription;
    let terminal = f.server.dispatcher.poll(&mut sub).unwrap();
    assert!(!sub.replay_pending());
    assert_eq!(terminal[0]["method"], "subscription.snapshot");
    assert_eq!(terminal[0]["params"]["complete"], true);
    assert_eq!(terminal[0]["params"]["chunk_index"], "1");
    assert_eq!(terminal[0]["params"]["timeline"], json!([]));
    assert_eq!(terminal[1]["method"], "subscription.synced");
    assert_eq!(terminal[1]["params"]["gseq"], "33");
}

#[test]
fn session_directory_event_is_mirrored_to_global_exactly_once() {
    let f = Fixture::new();
    let baseline = f
        .server
        .dispatcher
        .begin(
            &f.admin,
            Subscribe {
                session_ids: vec![],
                include_global: true,
                mode: "baseline".into(),
                cursor: None,
            },
        )
        .unwrap();
    let mut sub = baseline.subscription;
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    // 同一会话重复发布只留一条 / Repeated publishes for one session collapse into one event.
    f.server
        .dispatcher
        .publish_session_listed("ses_new", "desktop session", 1000)
        .unwrap();
    f.server
        .dispatcher
        .publish_session_listed("ses_new", "desktop session again", 1001)
        .unwrap();
    let updates = f.server.dispatcher.poll(&mut sub).unwrap();
    let listed: Vec<_> = updates
        .iter()
        .filter(|m| m["method"] == "event" && m["params"]["type"] == "session.listed")
        .collect();
    assert_eq!(listed.len(), 1, "{updates:?}");
    assert_eq!(listed[0]["params"]["stream_id"], "global");
    assert_eq!(listed[0]["params"]["data"]["session_id"], "ses_new");
    assert_eq!(listed[0]["params"]["data"]["title"], "desktop session");
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());

    // 不含 global 的会话订阅看不到目录事件 / A session-only subscription never receives it.
    let only_session = f
        .server
        .dispatcher
        .begin(&f.admin, f.request("baseline", None))
        .unwrap();
    assert!(only_session
        .notifications
        .iter()
        .all(|m| m["params"]["type"] != "session.listed"));
    // 非法 id 直接拒绝 / Invalid ids are rejected.
    assert_eq!(
        err_code(f.server.dispatcher.publish_session_listed("global", "x", 1000)),
        -32602
    );
    assert_eq!(
        err_code(f.server.dispatcher.publish_session_listed("", "x", 1000)),
        -32602
    );
}

#[test]
fn root_administrator_device_cannot_be_revoked() {
    let f = Fixture::new();
    let err = f
        .server
        .auth
        .revoke(&f.admin, auth::LOCAL_ADMIN_ID, 1000)
        .unwrap_err();
    assert_eq!(err.code, -32014);
    assert_eq!(err.message, "LOCAL_ADMIN_PROTECTED");
    // 根密钥仍然有效 / The root key still works.
    assert!(f.server.auth.by_token(&f.token, 1000).is_ok());
    // 普通设备照常可撤销 / Ordinary devices are still revocable.
    let (child, child_token) = f.child(vec![DeviceScope::Read]);
    f.server.auth.revoke(&f.admin, &child.id, 1000).unwrap();
    assert!(f.server.auth.by_token(&child_token, 1000).is_err());
}

#[tokio::test]
async fn websocket_revoke_of_root_administrator_is_refused_with_error_code() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let res = call(
        &mut ws,
        "revoke-root",
        "device.revoke",
        json!({
            "device_id": auth::LOCAL_ADMIN_ID,
            "command": {"id":"cmd-root","created_at_ms": auth::now_ms()}
        }),
    )
    .await;
    assert_eq!(res["error"]["code"], json!(-32014), "{res}");
    assert_eq!(
        res["error"]["data"]["code_name"],
        json!("LOCAL_ADMIN_PROTECTED")
    );
    // 普通设备仍然可以撤销 / Ordinary devices remain revocable.
    let (child, _) = f.child(vec![DeviceScope::Read]);
    let ok = call(
        &mut ws,
        "revoke-child",
        "device.revoke",
        json!({
            "device_id": child.id,
            "command": {"id":"cmd-child","created_at_ms": auth::now_ms()}
        }),
    )
    .await;
    assert_eq!(ok["result"]["revoked"], json!(true), "{ok}");
    let _ = ws.close(None).await;
    drop(ws);
    running.stop().await;
}

// 回合 A 收尾只能清理 A 自己的活块，已自动启动的排队回合 B 的活块要保留（W17p2 r2 P2）。
// Finalizing turn A clears only A's live block; the auto-started queued turn B keeps its snapshot.
#[test]
fn finalizing_one_turn_keeps_the_next_queued_turn_live_block() {
    let f = Fixture::new();
    for (mid, text) in [("m-a", "turn A partial"), ("m-b", "turn B partial")] {
        f.server
            .dispatcher
            .set_live(LiveBlock { reasoning: String::new(), session_id: "s-a".into(), message_id: mid.into(), rev: "1".into(), text: text.into(), thinking_tokens: None, updated_at_ms: None })
            .unwrap();
    }
    assert_eq!(f.server.dispatcher.live_message_ids("s-a"), vec!["m-a".to_owned(), "m-b".to_owned()]);
    f.server.dispatcher.clear_live_message("s-a", "m-a").unwrap();
    assert_eq!(f.server.dispatcher.live_message_ids("s-a"), vec!["m-b".to_owned()]);
}

#[test]
fn baseline_coalesces_adjacent_parts_without_losing_text_or_cursor() {
    let f = Fixture::new();
    f.server.auth.store.write_with(|tx, _| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES ('s-a','session')", [])?;
        let mut q = tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,'s-a',?2,'message.part',1,?2,?3)")?;
        for i in 0..3000u64 {
            let kind = if i < 2500 { "reasoning" } else { "text" };
            q.execute((format!("part-{i}"), i + 1, json!({"message_id":"m","step_id":"s","kind":kind,"text":format!("{i};")}).to_string()))?;
        }
        tx.execute("UPDATE stream SET last_seq=3000 WHERE id='s-a'", [])?;
        Ok(())
    }).unwrap();
    let b = f.server.dispatcher.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    let mut all = b.notifications;
    let mut pages = 1;
    while sub.replay_pending() {
        all.extend(f.server.dispatcher.poll(&mut sub).unwrap());
        pages += 1;
        assert!(pages < 8, "3000 deltas must not take one round trip per 32");
    }
    let events: Vec<Value> = all.iter().filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap().clone()).collect();
    assert!(events.len() < 20, "{}", events.len());
    let mut next = 1;
    let mut text = String::new();
    for event in &events {
        text.push_str(event["data"]["text"].as_str().unwrap());
        let seq: u64 = event["seq"].as_str().unwrap().parse().unwrap();
        assert!(seq >= next);
        next = seq + 1;
    }
    assert_eq!(next, 3001);
    assert_eq!(text, (0..3000).map(|i| format!("{i};")).collect::<String>());
    assert_eq!(events.iter().filter(|e| e["data"]["kind"] == "text").map(|e| e["data"]["text"].as_str().unwrap().matches(';').count()).sum::<usize>(), 500);
}

#[test]
fn lagging_subscription_reaches_terminal_after_thousands_of_message_parts() {
    let f = Fixture::new();
    f.append("s-a", "run.started", json!({"run_id":"long-run"}));
    let mut sub = f.server.dispatcher.begin(&f.admin, f.request("baseline", None)).unwrap().subscription;
    const PARTS: u64 = 6000;
    f.server.auth.store.write_with(|tx, _| {
        let mut q = tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,'s-a',?2,'message.part',1,1000,?3)")?;
        let data = json!({"message_id":"long-message","step_id":"long-step","kind":"text","text":"a small chunk"}).to_string();
        for i in 0..PARTS {
            q.execute((format!("part-{i}"), i + 2, &data))?;
        }
        tx.execute("UPDATE stream SET last_seq=?1 WHERE id='s-a'", [PARTS + 1])?;
        Ok(())
    }).unwrap();
    let body = f.server.auth.store.put_blob(b"long answer", "text/plain").unwrap();
    f.append("s-a", "message.finalized", json!({"message_id":"long-message","role":"assistant","content_ref":body}));
    let terminal = f.append("s-a", "run.finished", json!({"run_id":"long-run","status":"succeeded"}));

    let mut received = 0;
    let mut saw_finalized = false;
    let mut saw_terminal = false;
    while sub.through < terminal {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        assert!(!batch.is_empty(), "the tail must keep advancing");
        bounded_batch(&sub, &batch);
        for frame in batch {
            let event = &frame["params"];
            match event["type"].as_str() {
                Some("message.part") => {
                    received += 1;
                    assert_eq!(event["seq"], (received + 1).to_string());
                }
                Some("message.finalized") => {
                    assert_eq!(received, PARTS);
                    assert_eq!(event["data"]["order_source"], "durable_parts");
                    assert_eq!(event["data"]["parts_deferred"], true);
                    assert!(event["data"].get("parts").is_none());
                    assert_eq!(event["data"]["text"], "long answer");
                    saw_finalized = true;
                }
                Some("run.finished") => {
                    assert!(saw_finalized);
                    assert_eq!(event["data"]["status"], "succeeded");
                    saw_terminal = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(received, PARTS);
    assert!(saw_terminal);
}

#[test]
fn content_cursor_observes_unicode_and_invalidation_on_newer_event() {
    let f = Fixture::new();
    let d = &f.server.dispatcher;
    let append = |text: &str| {
        let blob = f.server.auth.store.put_blob(text.as_bytes(), "text/plain").unwrap();
        f.append("s-a", "message.finalized", json!({"message_id":"unicode","role":"assistant","content_ref":blob,"complete":true}));
    };
    let page = |offset: u64| d.message_content(json!({"session_id":"s-a","message_id":"unicode","offset":offset,"limit":2}));
    append("简🦀z文😀");
    assert_eq!(page(0).unwrap(), json!({"text":"简🦀","next_offset":2}));
    assert_eq!(page(2).unwrap(), json!({"text":"z文","next_offset":4}));
    append("新版本到改");
    assert_eq!(page(4).unwrap(), json!({"text":"改","next_offset":null}));
    assert_eq!(page(5).unwrap(), json!({"text":"","next_offset":null}));
    assert!(page(6).is_err());
    assert!(page(u64::MAX).is_err());
}
