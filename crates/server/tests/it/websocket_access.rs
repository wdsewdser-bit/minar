//! Who may open a WebSocket, and when it is closed again.

use super::*;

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
    f.server.auth.revoke(&f.admin, &child.id, auth::now_ms(), None).unwrap();
    assert_eq!(closed_code(&mut a).await, CLOSE_UNAUTHENTICATED);
    assert_eq!(closed_code(&mut b).await, CLOSE_UNAUTHENTICATED);
    assert!(running.connect(Some(&token), None, true).await.is_err());
    drop(a);
    drop(b);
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
    let cookie = h["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let running = Running::start(&f).await;
    let mut req = running.url.clone().into_client_request().unwrap();
    req.headers_mut().insert("host", "127.0.0.1:8787".parse().unwrap());
    req.headers_mut().insert("origin", origin.parse().unwrap());
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    initialize(&mut ws).await;
    let (_, _, s) = f.http("GET", "/auth/session", Some(origin), Some(&cookie), None, Value::Null).await;
    assert_eq!(
        f.http("POST", "/auth/logout", Some(origin), Some(&cookie), s["csrf_token"].as_str(), json!({})).await.0,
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
        f.server
            .auth
            .store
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
    let b = f.begin(&reader, f.request("baseline", None)).unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let accepted = call(
        &mut ws,
        "resume",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":f.cursor(&b.subscription.key,0)}),
    )
    .await;
    assert!(accepted["result"].is_object());
    f.server.auth.revoke(&f.admin, &reader.id, auth::now_ms(), None).unwrap();
    assert_eq!(closed_code(&mut ws).await, CLOSE_UNAUTHENTICATED);
    drop(ws);
    running.stop().await;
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
            let sent =
                tokio::select! {_=&mut stopped=>break,result=sink.send(Message::Ping(vec![7;125].into()))=>result};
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
    tokio::time::timeout(Duration::from_secs(30), ready_rx).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(f.server.auth.connection_count(&child), 1);
    f.server.auth.revoke(&f.admin, &child.id, auth::now_ms(), None).unwrap();
    let shutdown = tokio::time::timeout(Duration::from_secs(4), async {
        let mut timer = tokio::time::interval(Duration::from_millis(20));
        while f.server.auth.connection_count(&child) != 0 {
            timer.tick().await;
        }
    })
    .await;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), writer).await.unwrap().unwrap();
    drop(reader);
    assert!(shutdown.is_ok(), "server kept a revoked no-read Ping connection alive");
    assert!(running.connect(Some(&token), None, true).await.is_err());
    running.stop().await;
}
