//! 安全、边界及补发黄金契约 / Security, negative boundaries and replay golden contracts.
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use harness_server::{
    auth::{self, Allowlist, Device, COOKIE_NAME, TOKEN_DOMAIN},
    replay::{Cursor, LiveBlock, Subscribe},
    rpc::{CLOSE_PROTOCOL, CLOSE_UNAUTHENTICATED},
    Server,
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
        .set_live(LiveBlock {
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: rev.into(),
            text: text.into(),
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
            assert!(f.server.auth.authenticate(&h, None, 1000).is_err());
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
        .authenticate(&h, Some("http://127.0.0.1:8787"), 1000)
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
        assert_eq!(err_code(f.server.auth.authenticate(&h, None, 1000)), -32001);
    }
    assert!(f
        .server
        .auth
        .authenticate(&f.headers(None, true), None, 1000)
        .is_ok());
    for token in ["", "abc", &"0".repeat(64), &"A".repeat(64)] {
        let mut h = f.headers(None, false);
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert_eq!(err_code(f.server.auth.authenticate(&h, None, 1000)), -32001);
    }
}
#[test]
fn browser_never_accepts_bearer_and_native_never_accepts_cookie() {
    let f = Fixture::new();
    let origin = "http://127.0.0.1:8787";
    assert!(f
        .server
        .auth
        .authenticate(&f.headers(Some(origin), true), Some(origin), 1000)
        .is_err());
    let mut h = f.headers(Some(origin), false);
    h.insert(
        "cookie",
        format!("{COOKIE_NAME}={}", f.token).parse().unwrap(),
    );
    assert!(f.server.auth.authenticate(&h, Some(origin), 1000).is_ok());
    assert!(f.server.auth.authenticate(&h, None, 1000).is_err());
    h.insert(
        "authorization",
        format!("Bearer {}", f.token).parse().unwrap(),
    );
    assert!(f.server.auth.authenticate(&h, Some(origin), 1000).is_err());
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
async fn http_boundary_health_and_csrf_cookie_logout_contract() {
    let f = Fixture::new();
    let (status, _, v) = f
        .http("GET", "/healthz", None, None, None, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v, json!({"ok":true,"protocol_major":1}));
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
            Some(origin),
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
        .set_live(LiveBlock {
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: "3".into(),
            text: "stale".into()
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
    let tail = f.server.dispatcher.poll(&mut sub).unwrap();
    let mut seen = event_gseq(&replay.notifications);
    seen.extend(event_gseq(&tail));
    assert_eq!(seen, (2..=82).collect::<Vec<_>>());
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    let snapshots: Vec<_> = replay
        .notifications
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
            .set_live(LiveBlock {
                session_id: "s-a".into(),
                message_id: "m-a".into(),
                rev: rev.into(),
                text: "bad".into()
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
