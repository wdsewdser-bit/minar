use std::path::PathBuf;
use std::time::Duration;

use harness_tools::process_tree::is_process_alive;

use super::test_support::{command, Fixture};
use super::*;

fn fake_server_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fixtures/fake_mcp_server.mjs")
}

async fn wait_mcp_connected(registry: &ProviderRegistry, name: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let state = registry.mcp_get();
            if let Some(server) = state["runtime"]["servers"].as_array().unwrap().iter().find(|s| s["name"] == name) {
                if server["state"] == "connected" {
                    return state;
                }
                assert_ne!(server["state"], "error", "{server}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake MCP server never connected")
}

#[harness_fixture_test::test]
async fn mcp_settings_read_requires_manage() {
    use harness_types::DeviceScope::{Manage, Read};

    let f = Fixture::new();
    let allowlist = auth::Allowlist::new(vec!["127.0.0.1:1".into()], vec!["http://127.0.0.1:1".into()]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist).unwrap().with_runtime(Arc::clone(&f.service));
    let reader = Device { id: "test-reader".into(), scopes: vec![Read], ..f.admin.clone() };
    let manager = Device { id: "test-manager".into(), scopes: vec![Read, Manage], ..f.admin.clone() };
    let config = json!({"servers": {"sample": {
        "enabled": false, "command": "fixture-only", "args": ["sample-arg"],
        "env": {"SAMPLE": "sample-value"},
    }}});
    crate::rpc::dispatch(&server, &manager, "mcp.set", config).await.unwrap();

    let denied = crate::rpc::dispatch(&server, &reader, "mcp.get", json!({})).await.unwrap_err();
    assert_eq!((denied.code, denied.message), (-32002, "FORBIDDEN"));
    let editable = crate::rpc::dispatch(&server, &manager, "mcp.get", json!({})).await.unwrap();
    let sample = &editable["config"]["servers"]["sample"];
    assert_eq!(sample["args"], json!(["sample-arg"]));
    assert_eq!(sample["env"], json!({"SAMPLE": "sample-value"}));
    assert_eq!(editable["runtime"]["servers"][0]["state"], "disabled");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_settings_rpc_returns_while_tools_list_is_gated() {
    let f = Fixture::new();
    let allowlist = auth::Allowlist::new(vec!["127.0.0.1:1".into()], vec!["http://127.0.0.1:1".into()]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist).unwrap().with_runtime(Arc::clone(&f.service));
    let gate = f._dir.path().join("release-list");
    let waiting = gate.with_extension("waiting");
    let cfg = json!({"config":{"servers":{"slow":{
        "enabled":true, "command":"node", "args":[fake_server_script(), "slow"],
        "env":{"FAKE_MCP_LIST_GATE":gate}, "timeout_secs":60,
    }}}});
    let wait_for_gate = || async {
        f.until("the fake server to reach tools/list", || waiting.exists()).await;
    };
    let check_get = |server: crate::Server, admin: Device| async move {
        let value =
            tokio::time::timeout(Duration::from_secs(30), crate::rpc::dispatch(&server, &admin, "mcp.get", json!({})))
                .await
                .expect("mcp.get must return before tools/list is released")
                .unwrap();
        assert_eq!(value["config"]["servers"]["slow"]["enabled"], true);
        assert_eq!(value["runtime"]["servers"][0]["state"], "connecting");
        assert_eq!(value["runtime"]["tools"], json!([]));
    };
    for (method, params) in [("mcp.set", cfg), ("mcp.reconnect", json!({"server":"slow"}))] {
        // The WS dispatcher awaits each RPC before reading the next one, so the mutation
        // itself must return before the gate opens, not just concurrent direct reads.
        let result =
            tokio::time::timeout(Duration::from_secs(2), crate::rpc::dispatch(&server, &f.admin, method, params)).await;
        if result.is_err() {
            std::fs::write(&gate, "").unwrap(); // Allow regressions to terminate without a 60s wait.
        }
        let response = result.expect("MCP mutation must return before tools/list is released").unwrap();
        assert_eq!(response["runtime"]["servers"][0]["state"], "connecting");
        wait_for_gate().await;
        check_get(server.clone(), f.admin.clone()).await;
        std::fs::write(&gate, "").unwrap();
        wait_mcp_connected(&f.service.registry, "slow").await;
        std::fs::remove_file(&gate).unwrap();
        std::fs::remove_file(&waiting).unwrap();
    }
    f.shutdown().await;

    // Startup must also publish the persisted config before waiting on the child.
    let store = f.service.store.clone();
    let dispatcher = f.service.dispatcher.clone();
    let defaults = f.service.default_bindings.lock().unwrap().clone();
    let start = tokio::task::spawn_blocking(move || {
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
        Arc::new(RuntimeService::new(store, dispatcher, registry, defaults).unwrap())
    });
    let result = tokio::time::timeout(Duration::from_secs(2), start).await;
    if result.is_err() {
        std::fs::write(&gate, "").unwrap();
    }
    let restarted = result.expect("startup must return before tools/list is released").unwrap();
    wait_for_gate().await;
    check_get(server.with_runtime(Arc::clone(&restarted)), f.admin.clone()).await;
    std::fs::write(&gate, "").unwrap();
    wait_mcp_connected(&restarted.registry, "slow").await;
    restarted.shutdown().await;
}

// Exercise production stdio framing, the authenticated loopback, the real SessionToolRunner
// (and its permission gate), and the configured fake server running under McpHost.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_loopback_serializes_concurrent_run_code_batches() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "run-code-concurrent",
                json!({
                    "workspace_id": "isolated", "policy_id": "auto_approve",
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("shared.txt"), "shared").unwrap();
    let (endpoint, token, _) = f.service.registry.bridge_mcp().session_env(&sid).unwrap();
    let addr = endpoint.strip_prefix("http://").unwrap().strip_suffix("/mcp/tool").unwrap();
    let call = |id: &str, code: &str| {
        let body = json!({
            "tool": "run_code", "call_id": id,
            "arguments": {"code": code, "rationale": "Verify concurrent loopback calls finish successfully"}
        })
        .to_string();
        let token = &token;
        async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!("POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}: {body}");
            serde_json::from_str::<Value>(body).unwrap()
        }
    };
    let first = call(
        "first",
        r#"
        await h.write('first-in-batch.txt', 'started');
        while (!(await h.glob('release-first.txt')).files.length) {
            await new Promise(resolve => setTimeout(resolve, 20));
        }
        return 'first:' + (await h.read('shared.txt')).content;
    "#,
    );
    let second = async {
        f.until("the batch of the first run_code", || root.join("first-in-batch.txt").exists()).await;
        call("second", "return 'second:' + (await h.read('shared.txt')).content;").await
    };
    let release = async {
        f.until("the second run_code while the first batch is active", || {
            f.events(&sid, "tool.state")
                .iter()
                .any(|e| e["state"] == "running" && e["call_id"].as_str().is_some_and(|id| id.ends_with("_second")))
        })
        .await;
        std::fs::write(root.join("release-first.txt"), "go").unwrap();
    };
    let (first, second, ()) =
        tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(first, second, release) })
            .await
            .expect("concurrent run_code calls deadlocked");
    for (body, expected) in [(first, "first:shared"), (second, "second:shared")] {
        assert_eq!(body["ok"], true, "{body}");
        let result: Value = serde_json::from_str(body["output"].as_str().unwrap()).unwrap();
        assert_eq!(result["value"], expected);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_stdio_mcp_lists_and_dispatches_host_tools() {
    struct StdioMcp {
        child: std::process::Child,
        input: std::process::ChildStdin,
        lines: std::io::BufReader<std::process::ChildStdout>,
    }
    impl StdioMcp {
        fn start(endpoint: &str, token: &str, catalog: Option<&str>, scope: Option<&str>) -> Self {
            use std::process::Stdio;
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/mcp/harness-tools.mjs");
            let mut cmd = harness_process::command("node");
            cmd.arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .env("HARNESS_MCP_ENDPOINT", endpoint)
                .env("HARNESS_MCP_TOKEN", token)
                .env_remove("HARNESS_MCP_CATALOG")
                .env_remove("HARNESS_READONLY")
                .env_remove("HARNESS_MCP_SERVER")
                .env_remove("HARNESS_MCP_BUILTINS_ONLY");
            if let Some(scope) = scope {
                if scope == "harness" {
                    cmd.env("HARNESS_MCP_BUILTINS_ONLY", "true");
                } else {
                    cmd.env("HARNESS_MCP_SERVER", scope);
                }
            }
            if let Some(id) = catalog {
                cmd.env("HARNESS_MCP_CATALOG", id);
            }
            let mut child = cmd.spawn().unwrap();
            let input = child.stdin.take().unwrap();
            let lines = std::io::BufReader::new(child.stdout.take().unwrap());
            Self { child, input, lines }
        }
        fn request(&mut self, method: &str, params: Value) -> Value {
            use std::io::{BufRead, Write};
            writeln!(self.input, "{}", json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params})).unwrap();
            let mut line = String::new();
            self.lines.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }
    }
    impl Drop for StdioMcp {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let registry = &f.service.registry;
    let loopback = registry.bridge_mcp();
    let (endpoint, token, _) = loopback.session_env(&sid).unwrap();
    let state = f._dir.path().join("bridge-mcp-state.json");
    let config = json!({"config":{"servers":{"fake":{
        "enabled":true, "command":"node", "args":[fake_server_script(), "bridge"],
        "env":{"FAKE_MCP_TAG":"bridge-e2e", "FAKE_MCP_STATE_FILE":state}, "timeout_secs":10,
        "allowed_tools":["echo", "ping", "extra_op"]
    }}}});
    let pin = || loopback.pin_tools(&sid, &json!({"tools":registry.mcp_host.tools_schema_values()})).unwrap();
    let baseline = pin();
    assert!(baseline.tools.iter().all(|tool| !tool["name"].as_str().unwrap().starts_with("mcp__")));
    let mut no_catalog = StdioMcp::start(&endpoint, &token, None, None);
    let builtin_list = no_catalog.request("tools/list", json!({}));
    registry.mcp_set(&f.admin, config).await.unwrap();
    wait_mcp_connected(registry, "fake").await;
    let catalog = pin().id;
    assert_ne!(catalog, baseline.id);
    assert_eq!(pin().id, catalog);
    let mut mcp = StdioMcp::start(&endpoint, &token, Some(&catalog), None);
    assert_eq!(mcp.request("initialize", json!({}))["result"]["serverInfo"]["name"], "harness-tools");
    let listed = mcp.request("tools/list", json!({}));
    let builtin = builtin_list["result"]["tools"].as_array().unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(builtin.as_slice(), baseline.tools.as_ref());
    assert_eq!(&tools[..builtin.len()], builtin.as_slice());
    let defs = registry.mcp_host.tools_schema_values();
    let external: Vec<_> = defs
        .iter()
        .map(|def| {
            json!({
                "name":def["name"], "description":def["description"], "inputSchema":def["parameters"]
            })
        })
        .collect();
    assert_eq!(&tools[builtin.len()..], external.as_slice());
    assert_eq!(
        external.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
        ["mcp__fake__echo", "mcp__fake__ping"]
    );

    let mut claude = StdioMcp::start(&endpoint, &token, Some(&catalog), Some("fake"));
    let native_names = claude.request("tools/list", json!({}));
    let claude_tools = native_names["result"]["tools"].as_array().unwrap();
    let local_names: Vec<_> = claude_tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(local_names, ["echo", "ping"], "Claude must add the namespace exactly once");
    let name = format!("mcp__fake__{}", local_names[0]);
    let canonical = harness_providers::claude_bridge::restore_mcp_tool_name(&name);
    assert_eq!(canonical, "mcp__fake__echo");
    assert_eq!(harness_providers::claude_bridge::restore_mcp_tool_name("mcp__harness__mcp__fake__echo"), canonical);
    for (agy_name, params) in [
        ("mcp_harness_mcp__fake__echo", json!({"text":"hi"})),
        ("call_mcp_tool", json!({"ServerName":"harness", "ToolName":canonical, "Arguments":{"text":"hi"}})),
    ] {
        let (name, args) = harness_providers::agy_bridge::restore_mcp_tool_call(agy_name, &params);
        assert_eq!(name, canonical);
        assert_eq!(args, json!({"text":"hi"}));
    }

    let sse = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.done", "item":{
            "type":"function_call", "id":"item", "call_id":"gpt", "name":canonical,
            "arguments": "{\"text\":\"hi\"}"
        }}),
        json!({"type":"response.completed", "response":{}})
    );
    let mut gpt = harness_providers::sse_bytes_to_model_stream(
        Box::pin(futures_util::stream::iter([Ok(sse.into())])),
        harness_providers::ResponsesStreamDecoder::new(QuotaBucketId::new("gpt")),
        CancellationToken::new(),
    );
    assert!(
        matches!(gpt.next().await, Some(Ok(ModelEvent::ToolCall { name, input, .. })) if name == canonical && input == json!({"text":"hi"}))
    );

    let local_name = local_names[0].to_owned();
    let call = tokio::task::spawn_blocking(move || {
        claude.request(
            "tools/call",
            json!({
                "name":local_name, "arguments":{"text":"through-harness"}
            }),
        )
    });
    let permission = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(event) = f.events(&sid, "permission.requested").into_iter().next() {
                break event;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("external MCP tool must go through Harness approval");
    assert_eq!(permission["action"], "mcp__fake__echo");
    assert!(!call.is_finished());
    f.service
        .permission_reply(
            &f.admin,
            command(
                "bridge-mcp-approve",
                json!({
                    "permission_id":permission["permission_id"], "decision":"once"
                }),
            ),
        )
        .unwrap();
    let result = call.await.unwrap();
    assert_eq!(result["result"]["isError"], false, "{result}");
    assert!(result["result"]["content"][0]["text"].as_str().unwrap().contains("echo:bridge-e2e:through-harness"));
    assert_eq!(loopback.take_completed(&sid)[0].1, "mcp__fake__echo");

    std::fs::write(&state, r#"{"reverseOrder":true}"#).unwrap();
    registry.mcp_reconnect(&f.admin, json!({"server":"fake"})).await.unwrap();
    wait_mcp_connected(registry, "fake").await;
    assert_eq!(pin().id, catalog, "unchanged schema must preserve the prefix");
    std::fs::write(&state, r#"{"extraTool":true}"#).unwrap();
    registry.mcp_reconnect(&f.admin, json!({"server":"fake"})).await.unwrap();
    wait_mcp_connected(registry, "fake").await;
    let updated = pin().id;
    assert_ne!(updated, catalog);
    let next = StdioMcp::start(&endpoint, &token, Some(&updated), None).request("tools/list", json!({}));
    assert!(next["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "mcp__fake__extra_op"));
    // A fork that reuses the last options still sees the exact old catalog, not the current host table.
    let old = StdioMcp::start(&endpoint, &token, Some(&catalog), None).request("tools/list", json!({}));
    assert_eq!(old, listed);

    // The same loopback/stdio route used by Claude SDK now exposes only stable lazy wrappers.
    use harness_tools::mcp::lazy;
    let lazy_pin =
        || loopback.pin_tools(&sid, &json!({"tools":registry.mcp_host.model_tools_schema_values()})).unwrap();
    let lazy_catalog = lazy_pin();
    let mut lazy_client = StdioMcp::start(&endpoint, &token, Some(&lazy_catalog.id), Some("harness"));
    let offered = lazy_client.request("tools/list", json!({}));
    let names: Vec<_> =
        offered["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert!(names.contains(&lazy::DISCOVER) && names.contains(&lazy::CALL));
    assert!(names.iter().all(|name| !name.starts_with("mcp__fake__")));
    let described = lazy_client.request(
        "tools/call",
        json!({"name":lazy::DISCOVER,"arguments":{"action":"describe","name":"mcp__fake__ping"}}),
    );
    assert_eq!(described["result"]["isError"], false, "{described}");
    let detail: Value = serde_json::from_str(described["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    for _ in 0..2 {
        let result = lazy_client.request(
            "tools/call",
            json!({"name":lazy::CALL,"arguments":{
                "name":"mcp__fake__ping","schema_id":detail["schema_id"],"arguments":{}
            }}),
        );
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(result["result"]["content"][0]["text"].as_str().unwrap().contains("pong:"));
    }
    assert_eq!(lazy_pin().id, lazy_catalog.id);
    assert_eq!(lazy_client.request("tools/list", json!({})), offered);
    assert_eq!(loopback.take_completed(&sid).last().unwrap().1, "mcp__fake__ping");

    registry.mcp_set(&f.admin, json!({"config":{"servers":{}}})).await.unwrap();
    assert_eq!(pin().id, baseline.id);
    let disabled = StdioMcp::start(&endpoint, &token, None, None).request("tools/list", json!({}));
    assert_eq!(disabled, builtin_list);
    let stale_call = StdioMcp::start(&endpoint, &token, Some(&catalog), None)
        .request("tools/call", json!({"name":"mcp__fake__ping"}));
    assert_eq!(stale_call["result"]["isError"], true);
    assert!(stale_call["result"]["content"][0]["text"].as_str().unwrap().contains("CAPABILITY_UNSUPPORTED"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_mcp_host_rpc_persistence_startup_permissions_and_wire_stability() {
    let f = Fixture::new();

    // 1. No server is configured at first.
    let initial = f.service.registry.mcp_get();
    assert_eq!(initial["config"], json!({"servers": {}}));
    assert_eq!(initial["runtime"]["tools"].as_array().unwrap().len(), 0);

    // Non-Manage device cannot mutate MCP settings.
    let read_dev = Device {
        id: "reader".into(),
        label: "reader".into(),
        scopes: vec![harness_types::DeviceScope::Read],
        auth_revision: 1,
        created_at_ms: 0,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    assert!(f.service.registry.mcp_set(&read_dev, json!({"config": {"servers": {}}})).await.is_err());

    // 2. Configure and enable fake Node MCP server via mcp_set.
    let state_file = f._dir.path().join("mcp-state.json");
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":false}"#).unwrap();

    let cfg = json!({
        "config": {
            "eager_tool_definitions": true,
            "servers": {
                "switched-off": {"enabled": false, "command": ""},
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

    f.service.registry.mcp_set(&f.admin, cfg).await.unwrap();
    let updated = wait_mcp_connected(&f.service.registry, "fake").await;
    let srv_status = updated["runtime"]["servers"].as_array().unwrap().iter().find(|s| s["name"] == "fake").unwrap();
    assert_eq!(srv_status["state"], "connected");
    let pid1 = srv_status["pid"].as_u64().unwrap() as u32;
    assert!(is_process_alive(pid1));

    // 3. Session creation + Model turn: verify tools_schema injection, instructions in Layer 2,
    //    readOnlyHint auto-approval, and PermissionManager approval for non-read-only tools.
    let sid = f.create();

    // Script turn 1: Model calls mcp__fake__ping (readOnlyHint: true) and mcp__fake__echo (needs permission),
    // then finishes with text.
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ToolCall { call_id: CallId::new("c-ping"), name: "mcp__fake__ping".into(), input: json!({}) },
        ModelEvent::ToolCall {
            call_id: CallId::new("c-echo"),
            name: "mcp__fake__echo".into(),
            input: json!({"text": "hello-mcp"}),
        },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage { input_tokens: 100, output_tokens: 20, ..Default::default() },
        },
    ]);
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "done".into() },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage { input_tokens: 120, output_tokens: 10, ..Default::default() },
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
            f.service
                .store
                .list_events(&sid, 0, 100)
                .unwrap()
                .iter()
                .map(|e| (&e.event_type, &e.payload_json))
                .collect::<Vec<_>>()
        );
    }

    let perms = f.events(&sid, "permission.requested");
    assert_eq!(perms.len(), 1, "only non-readonly mcp__fake__echo should prompt");
    assert_eq!(perms[0]["action"], "mcp__fake__echo");
    let perm_id = perms[0]["permission_id"].as_str().unwrap().to_owned();
    f.service
        .permission_reply(&f.admin, command("perm-1", json!({"permission_id": perm_id, "decision": "once"})))
        .unwrap();

    let fin1 = f.finalized(&sid).await;
    assert_eq!(fin1["text"], "done");
    f.runs_finish(&sid, 1).await;

    let tool_states = f.events(&sid, "tool.state");
    assert!(tool_states.iter().any(|e| e["name"] == "mcp__fake__ping"
        && e["state"] == "completed"
        && e["output"].as_str().unwrap().contains("pong:e2e:srv1")));
    assert!(tool_states.iter().any(|e| e["name"] == "mcp__fake__echo"
        && e["state"] == "completed"
        && e["output"].as_str().unwrap().contains("echo:e2e:hello-mcp")));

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
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "rejected-real".into() }]);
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

    tokio::time::timeout(Duration::from_secs(30), async {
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
            command("perm-2", json!({"permission_id": perms2[1]["permission_id"], "decision": "reject"})),
        )
        .unwrap();
    let fin2 = f.finalized(&sid).await;
    assert_eq!(fin2["text"], "rejected-real");
    f.runs_finish(&sid, 2).await;

    // 5. Reconnect with reversed server order & verify wire tools_schema byte-for-byte stability!
    std::fs::write(&state_file, r#"{"reverseOrder":true,"extraTool":false}"#).unwrap();
    f.service.registry.mcp_reconnect(&f.admin, json!({"server": "fake"})).await.unwrap();
    let rec = wait_mcp_connected(&f.service.registry, "fake").await;
    let pid2 = rec["runtime"]["servers"].as_array().unwrap().iter().find(|s| s["name"] == "fake").unwrap()["pid"]
        .as_u64()
        .unwrap() as u32;
    assert_ne!(pid1, pid2);
    assert!(!is_process_alive(pid1));
    assert!(is_process_alive(pid2));

    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "stable".into() }]);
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
    f.runs_finish(&sid, 3).await;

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
    assert_eq!(serde_json::to_vec(&ant1["tools"]).unwrap(), serde_json::to_vec(&ant2["tools"]).unwrap());
    assert!(serde_json::to_string(&req_before.system_layers).unwrap().contains("Fake MCP instructions for srv1 (e2e)"));

    // 6. Reconnect with extra tool -> tools_schema bytes MUST change.
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":true}"#).unwrap();
    f.service.registry.mcp_reconnect(&f.admin, json!({"server": "fake"})).await.unwrap();
    wait_mcp_connected(&f.service.registry, "fake").await;
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "changed".into() }]);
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
    f.runs_finish(&sid, 4).await;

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
    let restarted_get = wait_mcp_connected(&svc2.registry, "fake").await;
    let restarted_fake =
        restarted_get["runtime"]["servers"].as_array().unwrap().iter().find(|s| s["name"] == "fake").unwrap();
    assert_eq!(restarted_fake["state"], "connected");
    let pid_restarted = restarted_fake["pid"].as_u64().unwrap() as u32;
    assert!(is_process_alive(pid_restarted));

    svc2.shutdown().await;
    assert!(!is_process_alive(pid_restarted));
}

#[harness_fixture_test::test]
async fn stored_mcp_settings_that_cannot_be_read_are_reported_and_kept() {
    let f = Fixture::new();
    let (registry, store) = (&f.service.registry, &f.service.store);
    let stored = |key: &'static str| store.read_with(move |c| harness_store::meta::get_raw(c, key)).unwrap();
    let without_command = r#"{"servers":{"docs":{"args":[]}}}"#;
    let with_bad_name = r#"{"servers":{"my__docs":{"command":"docs"}}}"#;
    for broken in [without_command, with_bad_name] {
        store.write_with(move |tx, _| harness_store::meta::set_raw(tx, "mcp_settings", broken)).unwrap();
        registry.set_store(store.clone());
        let state = registry.mcp_get();
        assert!(!state["config_error"].as_str().unwrap().is_empty());
        assert_eq!(state["config"], json!({"servers": {}}));
        assert_eq!(stored("mcp_settings").unwrap(), broken);

        let saved = registry.mcp_set(&f.admin, json!({"config": {"servers": {}}})).await.unwrap();
        assert!(saved.get("config_error").is_none());
        assert_eq!(stored("mcp_settings_unreadable").unwrap(), broken);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_tools_mode_and_rpc_routes_expose_mcp_tools() {
    let f = Fixture::new();
    let allowlist = auth::Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist).unwrap().with_runtime(Arc::clone(&f.service));

    // Verify RPC routes mcp.get / mcp.set / mcp.reconnect dispatch properly through registry.
    let init_get = crate::rpc::dispatch(&server, &f.admin, "mcp.get", json!({})).await.unwrap();
    assert_eq!(init_get["config"], json!({"servers": {}}));

    crate::rpc::dispatch(
        &server,
        &f.admin,
        "mcp.set",
        json!({
            "config": {
                "eager_tool_definitions": true,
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
    let set_res = wait_mcp_connected(&f.service.registry, "fake").await;
    assert_eq!(set_res["runtime"]["tools"].as_array().unwrap().len(), 2);

    crate::rpc::dispatch(&server, &f.admin, "mcp.reconnect", json!({"server": "fake"})).await.unwrap();
    let rec_res = wait_mcp_connected(&f.service.registry, "fake").await;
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

    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "classic-ok".into() }]);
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
    f.runs_finish(&sid, 1).await;

    let req = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(req.tools_schema["mode"], "classic_tools");
    let tool_names: Vec<&str> =
        req.tools_schema["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(tool_names.contains(&"mcp__fake__echo"));
    assert!(tool_names.contains(&"mcp__fake__ping"));
    assert!(!tool_names.contains(&"mcp__fake__crash"), "allowed_tools filter should exclude crash");

    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_mcp_actor_requests_keep_schema_stable_before_and_after_use() {
    use harness_tools::mcp::lazy;
    let f = Fixture::new();
    let registry = &f.service.registry;
    registry
        .mcp_set(
            &f.admin,
            json!({"config":{"servers":{"fake":{
                "enabled":true,"command":"node","args":[fake_server_script(),"lazy"],
                "allowed_tools":["ping","echo"]
            }}}}),
        )
        .await
        .unwrap();
    wait_mcp_connected(registry, "fake").await;
    let sid = f.create();
    let detail =
        lazy::discover(&registry.mcp_host.tools_schema_values(), json!({"action":"describe","name":"mcp__fake__ping"}))
            .unwrap();
    {
        let mut script = f.model.scripts.lock().unwrap();
        script.push_back(vec![ModelEvent::TextDelta { text: "no MCP needed".into() }]);
        script.push_back(vec![ModelEvent::ToolCall {
            call_id: CallId::new("list"),
            name: lazy::DISCOVER.into(),
            input: json!({"action":"list"}),
        }]);
        script.push_back(vec![ModelEvent::ToolCall {
            call_id: CallId::new("desc"),
            name: lazy::DISCOVER.into(),
            input: json!({"action":"describe","name":"mcp__fake__ping"}),
        }]);
        for n in [1, 2] {
            script.push_back(vec![ModelEvent::ToolCall {
                call_id: CallId::new(format!("ping-{n}")),
                name: lazy::CALL.into(),
                input: json!({"name":"mcp__fake__ping","schema_id":detail["schema_id"],"arguments":{}}),
            }]);
        }
        script.push_back(vec![ModelEvent::TextDelta { text: "finished".into() }]);
    }
    for (n, text) in [(1, "plain task"), (2, "now discover and call MCP")] {
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("lazy-{n}"),
                    json!({"session_id":sid,"skip_prefetch":true,
            "content":[{"type":"text","text":text}]}),
                ),
            )
            .await
            .unwrap();
        f.runs_finish(&sid, n).await;
    }
    let reqs = f.model.requests.lock().unwrap().clone();
    assert!(reqs.len() >= 6, "{}", reqs.len());
    let first = &reqs[0].tools_schema;
    assert!(first["tools"].as_array().unwrap().iter().any(|t| t["name"] == lazy::DISCOVER));
    assert!(first["tools"].as_array().unwrap().iter().any(|t| t["name"] == lazy::CALL));
    assert!(first["tools"].as_array().unwrap().iter().all(|t| !t["name"].as_str().unwrap().starts_with("mcp__fake__")));
    assert!(reqs.iter().all(|r| &r.tools_schema == first), "discovery or reuse changed the model catalog");
    let surface = |r: &PreparedRequest| {
        r.system_layers.iter().find_map(|layer| harness_context::sent_tool_surface_line(layer)).map(str::to_owned)
    };
    let line = surface(&reqs[0]);
    assert!(reqs.iter().all(|r| surface(r) == line), "discovery changed the tool surface line");
    let events = f.events(&sid, "tool.state");
    assert_eq!(events.iter().filter(|e| e["name"] == "mcp__fake__ping" && e["state"] == "completed").count(), 2);
    assert!(f.events(&sid, "permission.requested").is_empty());
    f.shutdown().await;
}
