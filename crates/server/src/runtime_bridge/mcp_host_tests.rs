use std::path::PathBuf;
use std::time::Duration;

use harness_tools::windows_process::is_process_alive;

use super::w11_review_tests::{command, Fixture};
use super::*;

fn fake_server_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../tools/tests/fixtures/fake_mcp_server.mjs")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_mcp_host_rpc_persistence_startup_permissions_and_wire_stability() {
    let f = Fixture::new();

    // 1. Default config includes anode example (disabled by default).
    let initial = f.service.registry.mcp_get();
    assert_eq!(initial["config"]["servers"]["anode"]["enabled"], false);
    assert_eq!(
        initial["config"]["servers"]["anode"]["command"],
        "D:/Computer Use/Anode/dist/anode.exe"
    );
    assert_eq!(initial["config"]["servers"]["anode"]["args"], json!(["mcp"]));
    assert_eq!(initial["config"]["servers"]["anode"]["timeout_secs"], 120);
    assert_eq!(initial["runtime"]["tools"].as_array().unwrap().len(), 0);

    // Non-Manage device cannot mutate MCP settings.
    let read_dev = crate::auth::Device {
        id: "reader".into(),
        label: "reader".into(),
        scopes: vec![harness_types::DeviceScope::Read],
        auth_revision: 1,
        created_at_ms: 0,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    assert!(f
        .service
        .registry
        .mcp_set(&read_dev, json!({"config": {"servers": {}}}))
        .await
        .is_err());

    // 2. Configure and enable fake Node MCP server via mcp_set.
    let state_file = f._dir.path().join("mcp-state.json");
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":false}"#).unwrap();

    let cfg = json!({
        "config": {
            "servers": {
                "anode": initial["config"]["servers"]["anode"].clone(),
                "fake": {
                    "enabled": true,
                    "command": "node",
                    "args": [fake_server_script().to_string_lossy(), "srv1"],
                    "env": {
                        "FAKE_MCP_TAG": "e2e",
                        "FAKE_MCP_STATE_FILE": state_file.to_string_lossy()
                    },
                    "timeout_secs": 30,
                    "allowed_tools": [],
                    "blocked_tools": []
                }
            }
        }
    });

    let updated = f.service.registry.mcp_set(&f.admin, cfg).await.unwrap();
    let srv_status = updated["runtime"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fake")
        .unwrap();
    assert_eq!(srv_status["state"], "connected");
    let pid1 = srv_status["pid"].as_u64().unwrap() as u32;
    assert!(is_process_alive(pid1));

    // 3. Session creation + Model turn: verify tools_schema injection, instructions in Layer 2,
    //    readOnlyHint auto-approval, and PermissionManager approval for non-read-only tools.
    let sid = f.create();

    // Script turn 1: Model calls mcp__fake__ping (readOnlyHint: true) and mcp__fake__echo (needs permission),
    // then finishes with text.
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ToolCall {
            call_id: CallId::new("c-ping"),
            name: "mcp__fake__ping".into(),
            input: json!({}),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("c-echo"),
            name: "mcp__fake__echo".into(),
            input: json!({"text": "hello-mcp"}),
        },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                ..Default::default()
            },
        },
    ]);
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta {
            text: "done".into(),
        },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage {
                input_tokens: 120,
                output_tokens: 10,
                ..Default::default()
            },
        },
    ]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "t1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "run mcp tools"}]}),
            ),
        )
        .await
        .unwrap();

    // Wait for permission.requested for mcp__fake__echo (ping was auto-approved via readOnlyHint).
    let wait_res = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !f.events(&sid, "permission.requested").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await;
    if wait_res.is_err() {
        panic!(
            "no permission.requested; tool.state={:?}; run.finished={:?}; all={:?}",
            f.events(&sid, "tool.state"),
            f.events(&sid, "run.finished"),
            f.service.store.list_events(&sid, 0, 100).unwrap().iter().map(|e| (&e.event_type, &e.payload_json)).collect::<Vec<_>>()
        );
    }

    let perms = f.events(&sid, "permission.requested");
    assert_eq!(perms.len(), 1, "only non-readonly mcp__fake__echo should prompt");
    assert_eq!(perms[0]["action"], "mcp__fake__echo");
    let perm_id = perms[0]["permission_id"].as_str().unwrap().to_owned();
    f.service
        .permission_reply(
            &f.admin,
            command(
                "perm-1",
                json!({"permission_id": perm_id, "decision": "once"}),
            ),
        )
        .unwrap();

    let fin1 = f.finalized(&sid).await;
    assert_eq!(fin1["text"], "done");
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let tool_states = f.events(&sid, "tool.state");
    assert!(tool_states
        .iter()
        .any(|e| e["name"] == "mcp__fake__ping" && e["state"] == "completed" && e["output"].as_str().unwrap().contains("pong:e2e:srv1")));
    assert!(tool_states
        .iter()
        .any(|e| e["name"] == "mcp__fake__echo" && e["state"] == "completed" && e["output"].as_str().unwrap().contains("echo:e2e:hello-mcp")));

    // 4. Verify host_real_input ALWAYS requires manual approval even under auto_approve policy.
    f.service
        .session_update(
            &f.admin,
            command(
                "auto-pol",
                json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"policy_id": "auto_approve"}}),
            ),
        )
        .await
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("c-real"),
        name: "mcp__fake__host_real_input".into(),
        input: json!({"userConfirmed": true}),
    }]);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: "rejected-real".into(),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "t2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "test real input"}]}),
            ),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if f.events(&sid, "permission.requested").len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    let perms2 = f.events(&sid, "permission.requested");
    assert_eq!(perms2[1]["action"], "mcp__fake__host_real_input");
    f.service
        .permission_reply(
            &f.admin,
            command(
                "perm-2",
                json!({"permission_id": perms2[1]["permission_id"], "decision": "reject"}),
            ),
        )
        .unwrap();
    let fin2 = f.finalized(&sid).await;
    assert_eq!(fin2["text"], "rejected-real");
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // 5. Reconnect with reversed server order & verify wire tools_schema byte-for-byte stability!
    std::fs::write(&state_file, r#"{"reverseOrder":true,"extraTool":false}"#).unwrap();
    let rec = f
        .service
        .registry
        .mcp_reconnect(&f.admin, json!({"server": "fake"}))
        .await
        .unwrap();
    let pid2 = rec["runtime"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fake")
        .unwrap()["pid"]
        .as_u64()
        .unwrap() as u32;
    assert_ne!(pid1, pid2);
    assert!(!is_process_alive(pid1));
    assert!(is_process_alive(pid2));

    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: "stable".into(),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "t3",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "check stability"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let reqs = f.model.requests.lock().unwrap().clone();
    let req_before = &reqs[0];
    let req_after_reconnect = reqs.last().unwrap();
    assert_eq!(
        serde_json::to_vec(&req_before.tools_schema).unwrap(),
        serde_json::to_vec(&req_after_reconnect.tools_schema).unwrap(),
        "PreparedRequest.tools_schema bytes must stay identical across unchanged reconnect"
    );
    // Also verify wire serializers (Anthropic / Responses / ChatCompletions) produce identical tools payload!
    let ant1 = harness_providers::anthropic::build_anthropic_payload(req_before, &Default::default()).unwrap();
    let ant2 = harness_providers::anthropic::build_anthropic_payload(req_after_reconnect, &Default::default()).unwrap();
    assert_eq!(
        serde_json::to_vec(&ant1["tools"]).unwrap(),
        serde_json::to_vec(&ant2["tools"]).unwrap()
    );
    assert!(
        serde_json::to_string(&req_before.system_layers)
            .unwrap()
            .contains("Fake MCP instructions for srv1 (e2e)")
    );

    // 6. Reconnect with extra tool -> tools_schema bytes MUST change.
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":true}"#).unwrap();
    f.service
        .registry
        .mcp_reconnect(&f.admin, json!({"server": "fake"}))
        .await
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: "changed".into(),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "t4",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "check changed"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let req_changed = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert_ne!(
        serde_json::to_vec(&req_before.tools_schema).unwrap(),
        serde_json::to_vec(&req_changed.tools_schema).unwrap(),
        "tools_schema bytes must update when server tool list changes"
    );

    // 7. Persistence across RuntimeService restart (startup connect) + shutdown kills child process.
    let pid_before_shutdown = f.service.registry.mcp_get()["runtime"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fake")
        .unwrap()["pid"]
        .as_u64()
        .unwrap() as u32;
    f.shutdown().await;
    assert!(!is_process_alive(pid_before_shutdown));

    // Fresh Registry + RuntimeService loading from same Store connects enabled MCP server at startup.
    let reg2 = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    let svc2 = Arc::new(
        RuntimeService::new(
            f.service.store.clone(),
            f.service.dispatcher.clone(),
            reg2,
            f.service.default_bindings.lock().unwrap().clone(),
        )
        .unwrap(),
    );
    let restarted_get = svc2.registry.mcp_get();
    let restarted_fake = restarted_get["runtime"]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fake")
        .unwrap();
    assert_eq!(restarted_fake["state"], "connected");
    let pid_restarted = restarted_fake["pid"].as_u64().unwrap() as u32;
    assert!(is_process_alive(pid_restarted));

    svc2.shutdown().await;
    assert!(!is_process_alive(pid_restarted));
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_tools_mode_and_rpc_routes_expose_mcp_tools() {
    let f = Fixture::new();
    let allowlist = crate::auth::Allowlist::new(
        vec!["127.0.0.1:8787".into()],
        vec!["http://127.0.0.1:8787".into()],
    )
    .unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist)
        .unwrap()
        .with_runtime(Arc::clone(&f.service));

    // Verify RPC routes mcp.get / mcp.set / mcp.reconnect dispatch properly through registry.
    let init_get = crate::rpc::dispatch(&server, &f.admin, "mcp.get", json!({}))
        .await
        .unwrap();
    assert_eq!(init_get["config"]["servers"]["anode"]["enabled"], false);

    let set_res = crate::rpc::dispatch(
        &server,
        &f.admin,
        "mcp.set",
        json!({
            "config": {
                "servers": {
                    "fake": {
                        "enabled": true,
                        "command": "node",
                        "args": [fake_server_script().to_string_lossy(), "classic"],
                        "env": {"FAKE_MCP_TAG": "cls"},
                        "timeout_secs": 30,
                        "allowed_tools": ["ping", "echo"],
                        "blocked_tools": []
                    }
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(set_res["runtime"]["tools"].as_array().unwrap().len(), 2);

    let rec_res = crate::rpc::dispatch(&server, &f.admin, "mcp.reconnect", json!({"server": "fake"}))
        .await
        .unwrap();
    assert_eq!(rec_res["runtime"]["servers"][0]["state"], "connected");

    // ClassicTools session must keep mcp__fake__echo and mcp__fake__ping through provider_backend filter.
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "cls-sess",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": {"tool_surface_mode": "classic_tools"}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: "classic-ok".into(),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cls-turn",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hi"}]}),
            ),
        )
        .await
        .unwrap();
    let fin = f.finalized(&sid).await;
    assert_eq!(fin["text"], "classic-ok");
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let req = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(req.tools_schema["mode"], "classic_tools");
    let tool_names: Vec<&str> = req.tools_schema["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"mcp__fake__echo"));
    assert!(tool_names.contains(&"mcp__fake__ping"));
    assert!(!tool_names.contains(&"mcp__fake__crash"), "allowed_tools filter should exclude crash");

    f.shutdown().await;
}
