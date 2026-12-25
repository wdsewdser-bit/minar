//! The WebSocket protocol: handshake, requests during a replay, slow and greedy clients.

use super::*;

// 慢探针只占后台工作者，不占 WS select 循环 / A slow probe occupies a worker, never the WS select loop.
#[test]
fn usage_refresh_does_not_block_same_socket_events_or_interrupt() {
    let mut f = Fixture::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(assert_usage_refresh_does_not_block(&mut f));
    // Let the runtime join the detached turn and connection tasks before removing the store.
    drop(rt);
    let Fixture { server, _dir, .. } = f;
    drop(server);
    _dir.close().expect("usage test released its store");
}

async fn assert_usage_refresh_does_not_block(f: &mut Fixture) {
    use harness_providers::agy_bridge::{AgyBridge, AgyBridgeConfig, AgyCommandRunner, SpawnedAgyTurn};
    use harness_server::runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService};
    use harness_types::{ProviderError, ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};
    use std::{
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio_util::sync::CancellationToken;
    struct Slow(AtomicUsize);
    impl AgyCommandRunner for Slow {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            Ok("fake".into())
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            unreachable!()
        }
        fn usage_for_account(
            &self,
            _: &Path,
            _: Option<&Path>,
            cancel: &CancellationToken,
            _: Duration,
        ) -> Result<String, ProviderError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(ProviderError::Cancelled)
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            unreachable!()
        }
    }
    struct NeverModel(Arc<std::sync::atomic::AtomicBool>);
    impl harness_providers::RequestProvider for NeverModel {
        fn capabilities(&self) -> harness_types::RequestCapabilities {
            harness_types::RequestCapabilities::native_api(300)
        }
        fn prepare(&self, r: harness_types::PreparedRequest) -> Result<harness_types::WireRequest, ProviderError> {
            Ok(harness_types::WireRequest {
                request_key: r.run_id.to_string(),
                provider_id: r.provider_id,
                model_id: r.model_id,
                wire_hash: "test".into(),
                payload: json!({}),
            })
        }
        fn start(
            &self,
            _: harness_types::WireRequest,
            _: CancellationToken,
        ) -> harness_providers::BoxFuture<Result<harness_providers::ModelStream, ProviderError>> {
            self.0.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(Box::pin(futures_util::stream::pending()) as harness_providers::ModelStream) })
        }
    }
    let runner = Arc::new(Slow(AtomicUsize::new(0)));
    let registry = Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    registry.set_agy_bridge(Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, ..Default::default() },
        runner.clone(),
    )));
    registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://agy".into(),
        models: vec!["gemini-4-hydrogen-high".into()],
        has_key: true,
        provider: None,
    });
    let model_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    registry.register(ProviderEntry {
        id: "test".into(),
        kind: "anthropic".into(),
        base_url: "".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: Some(Arc::new(NeverModel(model_started.clone()))),
    });
    let runtime = Arc::new(
        RuntimeService::new(
            f.server.auth.store.clone(),
            f.server.dispatcher.clone(),
            registry,
            vec![TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("test"),
                    model_id: "one".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            }],
        )
        .unwrap(),
    );
    let sid = runtime
        .session_create(
            &f.admin,
            json!({"workspace_id":"usage-test","command":{"id":"usage-create","created_at_ms":auth::now_ms()}}),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let accepted=runtime.turn_send(&f.admin,json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"run until interrupted"}],"command":{"id":"usage-running","created_at_ms":auth::now_ms()}})).await.unwrap();
    assert_eq!(accepted["status"], "queued");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !model_started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let run_id = f
        .server
        .auth
        .store
        .list_events(&sid, 0, 1000)
        .unwrap()
        .into_iter()
        .find(|e| e.event_type == "run.started")
        .unwrap()
        .payload_json["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.server = f.server.clone().with_runtime(runtime.clone());
    let running = Running::start(f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    call(&mut ws, "sub", "event.subscribe", json!({"session_ids":[sid],"include_global":false,"mode":"baseline"}))
        .await;
    loop {
        if recv(&mut ws).await["method"] == "subscription.synced" {
            break;
        }
    }
    // 1 发 usage.get；2 在探针未完成时必须收到快照 / Request usage; receive snapshot while probe still hangs.
    let res =
        tokio::time::timeout(Duration::from_secs(30), call(&mut ws, "usage", "usage.get", json!({}))).await.unwrap();
    assert_eq!(res["result"]["refreshing"], true);
    assert_eq!(res["result"]["stale"], true);
    tokio::time::timeout(Duration::from_secs(30), async {
        while runner.0.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // 3 推事件并发送中断；4 两者在同一连接都立刻可见 / Publish an event and interrupt; both arrive on the same socket promptly.
    f.append(&sid, "provider.warning", json!({"message":"usage concurrent event"}));
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":"interrupt","method":"turn.interrupt","params":{"session_id":sid,"run_id":run_id,"command":{"id":"usage-interrupt","created_at_ms":auth::now_ms()}}}).to_string())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut event = false;
        let mut interrupted = false;
        while !event || !interrupted {
            let frame = recv(&mut ws).await;
            if frame["params"]["type"] == "provider.warning" {
                event = true;
            }
            if frame["id"] == "interrupt" {
                assert_eq!(frame["result"]["status"], "requested", "{frame}");
                interrupted = true;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(runner.0.load(Ordering::SeqCst), 1);
    runtime.shutdown().await;
    drop(runtime);
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn oversized_rpc_reply_returns_error_without_closing_connection() {
    let f = Fixture::new();
    let label = "x".repeat(harness_types::rpc::MAX_WS_FRAME_BYTES);
    f.server
        .auth
        .store
        .register_device(harness_types::DeviceId::new("oversized"), label, "native", "oversized-test", &[], 1)
        .unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let reply = call(&mut ws, "large", "device.list", json!({})).await;
    assert_eq!(reply["id"], "large");
    assert_eq!(reply["error"]["data"]["code_name"], "RESULT_TOO_LARGE");
    assert!(reply.get("result").is_none());

    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute("UPDATE device SET label = 'Phone' WHERE id = 'oversized'", [])?;
            Ok(())
        })
        .unwrap();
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
    ws.feed(Message::text(
        json!({"jsonrpc":"2.0","id":"sub","method":"event.subscribe",
        "params":{"session_ids":["s-a"],"include_global":false,"mode":"baseline"}})
        .to_string(),
    ))
    .await
    .unwrap();
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":"list","method":"device.list",
        "params":{}})
        .to_string(),
    ))
    .await
    .unwrap();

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
    ws.feed(Message::text(
        json!({"jsonrpc":"2.0","id":"first","method":"event.subscribe",
        "params":{"session_ids":["s-a"],"include_global":false,"mode":"baseline"}})
        .to_string(),
    ))
    .await
    .unwrap();
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":"second","method":"event.subscribe",
        "params":{"session_ids":["s-b"],"include_global":false,"mode":"baseline"}})
        .to_string(),
    ))
    .await
    .unwrap();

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
        assert_eq!(
            frame["params"]["subscription_key"], second_key,
            "old subscription frame after replacement: {frame}"
        );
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
        readers.push(std::thread::spawn(move || {
            store
                .read_with(|_| {
                    ready.send(()).unwrap();
                    // Give a regressed single-threaded runtime a way out so the test fails rather than hangs.
                    let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(4));
                    Ok(())
                })
                .unwrap()
        }));
        ready_rx.await.unwrap();
    }

    let mut ws = {
        let start = std::time::Instant::now();
        let connection = running.connect(Some(&f.token), None, true);
        tokio::pin!(connection);
        let pending = tokio::time::timeout(Duration::from_millis(150), &mut connection).await;
        // While the upgrade is pending, the only Tokio worker can still serve other work.
        let health = f
            .server
            .clone()
            .router()
            .oneshot(Request::builder().uri("/healthz").header("host", "127.0.0.1:8787").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let elapsed = start.elapsed();
        drop(release);
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(
            pending.is_err() && elapsed < Duration::from_secs(3),
            "the upgrade should wait for a connection without blocking the runtime ({elapsed:?})"
        );
        assert_eq!(health.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(30), connection).await.unwrap().unwrap()
    };
    assert_eq!(initialize(&mut ws).await["id"], "init");
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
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
        let init = call(
            ws,
            "init",
            "initialize",
            json!({
                "client":{"name":"test","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},
                "features":[LIVE_BLOCK_DELTA_V1],"client_instance_id":"test"
            }),
        )
        .await;
        assert_eq!(init["result"]["capabilities"][LIVE_BLOCK_DELTA_V1], true);
    }
    opt_in(&mut current).await;
    live(&f, "1", "before");
    let mut cursor = Value::Null;
    for ws in [&mut old, &mut current] {
        let accepted = call(
            ws,
            "sub",
            "event.subscribe",
            json!({
                "session_ids":["s-a"],"include_global":true,"mode":"baseline"
            }),
        )
        .await;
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
    let accepted = call(
        &mut resumed,
        "resume",
        "event.subscribe",
        json!({
            "session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":cursor.clone(),
        }),
    )
    .await;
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
    let invalid = call(
        &mut resumed,
        "invalid",
        "event.subscribe",
        json!({
            "session_ids":["s-a"],"include_global":true,"mode":"resume","cursor":cursor,
        }),
    )
    .await;
    assert_eq!(invalid["error"]["code"], -32011);
    let accepted = call(
        &mut resumed,
        "reset",
        "event.subscribe",
        json!({
            "session_ids":["s-a"],"include_global":true,"mode":"baseline",
        }),
    )
    .await;
    assert!(accepted["result"].is_object());
    let reset = recv(&mut resumed).await;
    assert_eq!(reset["method"], "subscription.snapshot");
    assert_eq!(reset["params"]["live_blocks"][0]["text"], "changed");
    assert_eq!(recv(&mut resumed).await["method"], "subscription.synced");
    drop(resumed);
    running.stop().await;
}

#[tokio::test]
async fn websocket_initialize_timeout_and_invalid_wire_contract() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    assert_eq!(call(&mut ws, "early", "device.list", json!({})).await["error"]["code"], -32600);
    assert_eq!(call(&mut ws,"bad-version","initialize",json!({"client":{"name":"t","version":"1"},"protocol":{"major":2,"min_minor":0,"max_minor":0},"client_instance_id":"x"})).await["error"]["code"],-32003);
    assert_eq!(closed_code(&mut ws).await, CLOSE_PROTOCOL);
    drop(ws);
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    for (wire, code) in [
        ("[{}]", -32600),
        ("{", -32700),
        (r#"{"jsonrpc":"2.0","method":"device.revoke","params":{}}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":7,"method":"device.list"}"#, -32600),
    ] {
        ws.send(Message::text(wire)).await.unwrap();
        assert_eq!(recv(&mut ws).await["error"]["code"], code);
    }
    assert_eq!(call(&mut ws, "unknown", "not.a.method", json!({})).await["error"]["code"], -32601);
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
    assert_eq!(call(&mut ws, "denied", "device.list", json!({})).await["error"]["code"], -32002);
    let acceptance =
        call(&mut ws, "sub", "event.subscribe", json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}))
            .await;
    assert!(acceptance.get("result").is_some());
    assert_eq!(recv(&mut ws).await["method"], "subscription.snapshot");
    assert_eq!(recv(&mut ws).await["method"], "subscription.synced");
    f.append("s-a", "message.finalized", json!({"message_id":"m-a"}));
    assert_eq!(recv(&mut ws).await["params"]["type"], "message.finalized");
    assert_eq!(recv(&mut ws).await["method"], "subscription.watermark");
    f.server.auth.revoke(&f.admin, &reader.id, auth::now_ms(), None).unwrap();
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
    assert_eq!(call(&mut ws, "secret", "initialize", init.clone()).await["error"]["code"], -32602);
    init.as_object_mut().unwrap().remove("token");
    assert!(call(&mut ws, "init", "initialize", init).await["result"].is_object());
    assert_eq!(call(&mut ws, "exec", "daemon.control", json!({"action":"start"})).await["error"]["code"], -32002);
    assert_eq!(
        call(&mut ws, "send", "turn.send", json!({"features":{"enable_rationale":false}})).await["error"]["code"],
        -32007
    );
    // Exactly one MiB is parsed. One byte more ends the connection, perhaps while the frame is still being sent.
    let base = json!({"jsonrpc":"2.0","id":"limit","method":"unknown","params":{"pad":""}}).to_string();
    let exact = base.replacen("\"pad\":\"\"", &format!("\"pad\":\"{}\"", "x".repeat(1024 * 1024 - base.len())), 1);
    assert_eq!(exact.len(), 1024 * 1024);
    ws.send(Message::text(exact)).await.unwrap();
    assert_eq!(recv(&mut ws).await["error"]["code"], -32601);
    let _ = ws.send(Message::Binary(vec![0; 1024 * 1024 + 1].into())).await;
    let answer = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap();
    assert!(!matches!(answer, Some(Ok(Message::Text(_) | Message::Binary(_)))), "{answer:?}");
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
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for ShapedSocket {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            if let Some(delay) = &mut self.next {
                if delay.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.next = None;
            }
            let chunk = buf.len().min(4096);
            match Pin::new(&mut self.io).poll_write(cx, &buf[..chunk]) {
                Poll::Ready(Ok(n)) if n > 0 => {
                    let jitter = if self.sent < 8192 && self.sent + n >= 8192 { 2250 } else { 0 };
                    self.sent += n;
                    self.next =
                        Some(Box::pin(sleep(Duration::from_micros(n as u64 * 1_000_000 / 65536 + jitter * 1000))));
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
    let shaped = ShapedSocket { io: server, sent: 0, next: None };
    let router = f.server.clone().router();
    let serving = tokio::spawn(async move {
        axum::serve(Once(Some(shaped)), router).await.unwrap();
    });
    let mut request = "ws://127.0.0.1:8787/rpc".into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {}", f.token).parse().unwrap());
    request.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::client_async(request, client).await.unwrap();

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
    let accept = call(
        &mut ws,
        "subscribe",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":false,"mode":"baseline"}),
    )
    .await;
    assert_eq!(accept["result"]["cut_gseq"], "100");
    for i in 0..128 {
        ws.send(Message::text(json!({"jsonrpc":"2.0","id":i.to_string(),"method":"device.list"}).to_string()))
            .await
            .unwrap();
    }
    let mut synced = false;
    let mut replies = 0;
    while !synced || replies < 128 {
        let frame = recv(&mut ws).await;
        match frame["method"].as_str() {
            Some("subscription.synced") => synced = true,
            Some("subscription.snapshot") => {}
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
