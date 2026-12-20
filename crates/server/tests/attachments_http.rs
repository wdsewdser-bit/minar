use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use harness_server::{
    auth::{self, Allowlist},
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::WorkspaceId;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
fn fixture() -> (tempfile::TempDir, Store, Server, String) {
    let d = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(d.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let s = Store::open(cfg).unwrap();
    s.create_workspace(WorkspaceId::new("w"), "/tmp/w", "/tmp/w", 0)
        .unwrap();
    s.write_with(|tx,_|{for sid in ["a","b"]{tx.execute("INSERT INTO stream(id,kind,last_seq)VALUES(?1,'session',0)",[sid])?;tx.execute("INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)VALUES(?1,'w','test','med','med','test','m','{}','{}','{}','idle',0,0)",[sid])?;}Ok(())}).unwrap();
    let server = Server::new(
        s.clone(),
        Allowlist::new(
            vec!["127.0.0.1:18791".into()],
            vec!["http://127.0.0.1:18791".into()],
        )
        .unwrap(),
    )
    .unwrap();
    let key = auth::load_or_create_key(&d.path().join("auth")).unwrap();
    server.auth.bootstrap(&key, auth::now_ms()).unwrap();
    (d, s, server, key)
}
#[tokio::test]
async fn upload_is_authenticated_size_limited_and_owned_by_session() {
    let (_d, store, server, key) = fixture();
    let router = server.router();
    let request = |url: &str, key: Option<&str>, body: Vec<u8>| {
        let mut r = Request::builder()
            .method("POST")
            .uri(url)
            .header("host", "127.0.0.1:18791")
            .header("content-type", "text/plain");
        if let Some(key) = key {
            r = r.header("authorization", format!("Bearer {key}"));
        }
        r.body(Body::from(body)).unwrap()
    };
    let url = "/api/sessions/a/attachments/upload/note.txt";
    assert_eq!(
        router
            .clone()
            .oneshot(request(url, None, b"hello".to_vec()))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = router
        .clone()
        .oneshot(request(url, Some(&key), vec![b'x'; 2 * 1024 * 1024]))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "upload must override the default 1MiB limit"
    );
    let a: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let id = a["id"].as_str().unwrap();
    assert!(store.attachment("b", id).unwrap().is_none());
    assert!(store.attachment("a", id).unwrap().is_some());
    let download = |sid: &str| {
        Request::builder()
            .uri(format!("/api/sessions/{sid}/attachments/{id}"))
            .header("host", "127.0.0.1:18791")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap()
    };
    let response = router.clone().oneshot(download("a")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-disposition"], "attachment");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        router
            .clone()
            .oneshot(download("b"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        router
            .oneshot(request(url, Some(&key), vec![0; 20 * 1024 * 1024 + 1]))
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
#[tokio::test]
async fn unauthenticated_upload_is_rejected_before_body_is_read() {
    use futures_util::StreamExt;
    let (_d, _s, server, _key) = fixture();
    // A body that never finishes: the 401 must not wait for it to be buffered.
    let body = futures_util::stream::once(async {
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"x"))
    })
    .chain(futures_util::stream::pending());
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions/a/attachments/upload/note.txt")
        .header("host", "127.0.0.1:18791")
        .header("authorization", format!("Bearer {}", "0".repeat(64)))
        .body(Body::from_stream(body))
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        server.router().oneshot(request),
    )
    .await
    .expect("auth must run before the upload body is read")
    .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
#[tokio::test]
async fn revoking_a_device_during_upload_prevents_attachment_storage() {
    let (_d, store, server, key) = fixture();
    let (grant, token) = server
        .auth
        .consume(&key, "test", "native", true, auth::now_ms())
        .unwrap();
    assert_eq!(grant.expires_at_ms, None);
    let auth = server.auth.clone();
    // The body is polled only after the initial authentication check.
    let body = futures_util::stream::once(async move {
        auth.revoke_session(&grant.device_id, auth::now_ms()).unwrap();
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"hello"))
    });
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions/a/attachments/upload/note.txt")
        .header("host", "127.0.0.1:18791")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "text/plain")
        .body(Body::from_stream(body))
        .unwrap();
    let response = server.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let count: i64 = store
        .read_with(|db| Ok(db.query_row("SELECT count(*) FROM attachment", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(count, 0);
}
#[tokio::test]
async fn cookie_upload_requires_origin_and_csrf() {
    let (_d, _s, server, _key) = fixture();
    let router = server.clone().router();
    let login = Request::builder()
        .method("POST")
        .uri("/auth/local/browser")
        .header("host", "127.0.0.1:18791")
        .header("origin", "http://127.0.0.1:18791")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(login).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let probe = Request::builder()
        .uri("/auth/session")
        .header("host", "127.0.0.1:18791")
        .header("origin", "http://127.0.0.1:18791")
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(probe).await.unwrap();
    let session: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    for csrf in [None, Some("bad"), session["csrf_token"].as_str()] {
        let mut r = Request::builder()
            .method("POST")
            .uri("/api/sessions/a/attachments/upload/a.txt")
            .header("host", "127.0.0.1:18791")
            .header("origin", "http://127.0.0.1:18791")
            .header("cookie", &cookie)
            .header("content-type", "text/plain");
        if let Some(csrf) = csrf {
            r = r.header("x-harness-csrf", csrf);
        }
        let response = router
            .clone()
            .oneshot(r.body(Body::from("hello")).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if csrf == session["csrf_token"].as_str() {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    let _ = json!({});
}

#[tokio::test]
async fn user_image_upload_succeeds_even_after_hundreds_of_tool_screenshots() {
    let (_d, store, server, key) = fixture();
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    let blob = store.put_blob(&png, "image/png").unwrap();
    store
        .write_with(move |tx, _| {
            for i in 0..205 {
                let id = format!("att_tool_{i:064x}");
                tx.execute(
                    "INSERT INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,'a',?2,'screenshot','image/png',?3,100,1)",
                    (&id, &blob.blake3, 1024 * 1024i64),
                )?;
            }
            Ok(())
        })
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions/a/attachments/upload/image.png")
        .header("host", "127.0.0.1:18791")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "image/png")
        .body(Body::from(png))
        .unwrap();
    let response = server.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
