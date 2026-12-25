//! Reads that run beside each other on one WebSocket.

use super::*;

fn enable_parallel_read_test_runtime(f: &mut Fixture) {
    use harness_providers::claude_bridge::{ClaudeBridge, ClaudeBridgeConfig};
    use harness_server::runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService};
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};

    let registry = Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(ClaudeBridgeConfig::default())));
    registry.register(ProviderEntry {
        id: "fixture".into(),
        kind: "anthropic".into(),
        base_url: "https://fixture.invalid".into(),
        models: vec!["model".into()],
        has_key: false,
        provider: None,
    });
    let runtime = RuntimeService::new(
        f.server.auth.store.clone(),
        f.server.dispatcher.clone(),
        registry,
        vec![TierBindingInfo {
            tier: Tier::Med,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fixture"),
                model_id: "model".into(),
                default_thinking: ThinkingLevel::Medium,
            },
            fallback: None,
        }],
    )
    .unwrap();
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
    ws.send(parallel_read_request(
        "replay",
        "event.subscribe",
        json!({
            "session_ids": [], "include_global": true, "mode": "baseline"
        }),
    ))
    .await
    .unwrap();
    let first = recv(&mut ws).await;
    assert_eq!(first["id"], "replay", "catalog queries waiting for permits must not block replay: {first}");
    assert!(first["result"]["subscription_key"].is_string(), "{first}");
    loop {
        let frame = recv(&mut ws).await;
        if frame["method"] == "subscription.synced" {
            break;
        }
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
    ws.feed(parallel_read_request(
        "create",
        "session.create",
        json!({
            "title":"Visible after write", "workspace_id":"default",
            "command":{"id":"parallel-order-create","created_at_ms":auth::now_ms()}
        }),
    ))
    .await
    .unwrap();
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
    // More than PARALLEL_READ_CAP in rpc/connection.rs.
    for i in 0..20 {
        let id = format!("read-{i}");
        ws.feed(parallel_read_request(&id, "usage.get", json!({}))).await.unwrap();
        expected.insert(id);
    }
    ws.send(parallel_read_request("normal", "device.list", json!({}))).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), ws.next()).await.is_err(),
        "the read cap must hold back later requests, not reply or close while all permits are held"
    );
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
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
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
        tokio::time::timeout(Duration::from_secs(30), ready).await.unwrap().unwrap();
        ws.send(parallel_read_request("detached", "session.events", json!({"session_id":"s-a"}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while slots.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("read must acquire the last global permit");
        ws.close(None).await.unwrap();
        drop(ws);
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.server.auth.connection_count(&f.admin) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the old connection must close with the blocking job in flight");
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
