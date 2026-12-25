//! The server before and after a hot switch.

use super::*;

#[tokio::test]
async fn hot_mcp_rebind_preserves_original_token_and_completed_results() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let dispatcher = crate::Dispatcher::new(store.clone()).unwrap();
    let first = BridgeMcpServer::new();
    first.register_session("fixture", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
    let scope = "fixture-hot-token";
    let cancel = CancellationToken::new();
    first.bind_bridge_turn(
        "fixture",
        "run".into(),
        &cancel,
        cancel.clone(),
        Some((scope.into(), Arc::new(harness_runtime::TurnInputControl::default()))),
    );
    let features = harness_types::HarnessFeatures {
        tool_surface_mode: harness_types::ToolSurfaceMode::ClassicTools,
        ..harness_types::HarnessFeatures::ultra_saver()
    };
    let schema = harness_types::features::tool_surface_for_features(&features);
    let catalog = first
        .pin_catalog("fixture", &schema, CatalogOptions { jobs: true, claude_sdk: true, ..Default::default() })
        .unwrap();
    assert!(catalog.tools.iter().any(|tool| tool["name"] == "read"));
    // Preserved even if the native batch already got its reply, since the host
    // still aggregates this result to close the same step.
    first.record_completed_for_test(
        "fixture",
        CallId::new("once"),
        "read".into(),
        ToolExecResult::ok_readonly("one result"),
    );
    let base = first.inner.sessions.lock().unwrap().get("fixture").unwrap().token.clone();
    let address = first.ensure_started().unwrap();
    let port = first.hot_port().unwrap();
    let target = format!("127.0.0.1:{port}");
    let list_request = format!(
        "GET /mcp/tool HTTP/1.1\r\nHost: {target}\r\nX-Harness-Mcp-Token: {scope}\r\nX-Harness-Mcp-Catalog: {}\r\nConnection: close\r\n\r\n",
        catalog.id,
    );
    let (status, before) = raw_http(&target, &list_request).await;
    assert_eq!(status, 200);
    first.set_hot_keeper_endpoint("fixture-keeper".into());
    first.hot_begin_handoff(42);
    first.hot_set_admission(false);
    let request = format!("POST /mcp/tool HTTP/1.1\r\nHost: {target}\r\nX-Harness-Mcp-Token: {scope}\r\nX-Harness-Mcp-Call-Key: never-admitted\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{}}");
    let (status, body) = raw_http(&target, &request).await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(body.trim()).unwrap(),
        json!({
            "handoff":{"resend":"not_started","keeper":"fixture-keeper","deploy_id":42}
        })
    );
    let saved = first.snapshot_hot_session("fixture").await.unwrap();
    let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    first.release_hot_listener().await.unwrap();

    let next = BridgeMcpServer::new();
    let throwaway = next.register_session("fixture", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
    assert_ne!(base, throwaway);
    next.bind_bridge_turn(
        "fixture",
        "run".into(),
        &cancel,
        cancel.clone(),
        Some(("temporary-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
    );
    next.bind_hot_listener(port).unwrap();
    assert_eq!(next.ensure_started().unwrap(), address);
    next.restore_hot_session("fixture", saved, store, dispatcher).unwrap();
    let request = r#"{"tool":"read","arguments":{}}"#;
    assert_eq!(raw_post(&target, scope, request).await.0, 503);
    next.hot_set_admission(true);
    let (status, after) = raw_http(&target, &list_request).await;
    assert_eq!(status, 200);
    assert_eq!(after, before, "the original SDK catalog must discover the same tools");
    assert_eq!(raw_post(&target, "temporary-scope", request).await.0, 401);
    assert_eq!(raw_post(&target, &throwaway, request).await.0, 401);
    assert_eq!(raw_post(&target, &base, request).await.0, 401);
    assert_eq!(raw_post(&target, scope, request).await.0, 200);
    let results = next.take_completed("fixture");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0.as_str(), "once");
    assert_eq!(results[0].2.output, "one result");
    next.shutdown();
}

#[tokio::test]
async fn hot_mcp_deploy_uses_authenticated_claude_scope_even_with_fork_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let server = BridgeMcpServer::new();
    let enqueues = Arc::new(Mutex::new(Vec::new()));
    let observed = enqueues.clone();
    server.set_hot_deployer(move |sid, path| {
        observed.lock().unwrap().push((sid, path));
        Box::pin(async { Ok(json!({"deploy_id":42,"status":"queued"})) })
    });
    let cancel = CancellationToken::new();
    server.register_session("owner", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
    server.bind_bridge_turn(
        "owner",
        "run".into(),
        &cancel,
        cancel.clone(),
        Some(("owner-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
    );
    let catalog = server
        .pin_catalog("owner", &json!({}), CatalogOptions { jobs: true, claude_sdk: true, ..Default::default() })
        .unwrap();
    assert!(catalog.tools.iter().any(|t| t["name"] == "deploy_hot"));
    let request = || {
        Json(McpToolRequest {
            tool: "deploy_hot".into(),
            arguments: json!({"release_dir":dir.path(),"session":"not-the-owner"}),
            call_id: None,
        })
    };
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-catalog", catalog.id.parse().unwrap());
    headers.insert("x-harness-mcp-token", "owner-scope".parse().unwrap());
    let (code, response) = handle_mcp_tool(State(server.inner.clone()), headers.clone(), request()).await;
    assert_eq!(code, StatusCode::OK);
    assert!(response["output"].as_str().unwrap().contains("queued"));
    server.register_session("fork", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
    server.update_access("fork", |access| access.is_subagent = true);
    server.bind_bridge_turn(
        "fork",
        "child-run".into(),
        &cancel,
        cancel.clone(),
        Some(("fork-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
    );
    server.adopt_catalog("fork", &catalog).unwrap();
    headers.insert("x-harness-mcp-token", "fork-scope".parse().unwrap());
    assert_eq!(handle_mcp_tool(State(server.inner.clone()), headers, request()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(*enqueues.lock().unwrap(), [("owner".to_owned(), dir.path().to_owned())]);
}
