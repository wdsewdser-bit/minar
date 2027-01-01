use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_store::{Store, StoreConfig};
use harness_tools::jobs::CancelToken;
use harness_tools::mcp::{
    qualify_mcp_tool_name, validate_mcp_config, McpConfig, McpConnectionState, McpHost, McpServerConfig,
};
use harness_tools::process_tree::is_process_alive;
use serde_json::json;

fn fake_server_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("fake_mcp_server.mjs")
}

fn make_server(tag: &str, srv_arg: &str, state_file: Option<&Path>) -> McpServerConfig {
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_TAG".to_owned(), tag.to_owned());
    if let Some(p) = state_file {
        env.insert("FAKE_MCP_STATE_FILE".to_owned(), p.to_string_lossy().into_owned());
    }
    McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec![fake_server_script().to_string_lossy().into_owned(), srv_arg.to_owned()],
        env,
        cwd: None,
        timeout_secs: 30,
        allowed_tools: Vec::new(),
        blocked_tools: vec!["crash_blocked".to_owned()],
    }
}

#[test]
fn a_configuration_with_a_mistake_is_refused() {
    let check = |name: &str, server: serde_json::Value| {
        validate_mcp_config(&serde_json::from_value(json!({ "servers": { name: server } })).unwrap())
    };
    let ok = json!({ "enabled": true, "command": "docs" });
    for (name, server, mistake) in [
        ("", ok.clone(), "MCP server name must not be empty"),
        ("a__b", ok.clone(), "MCP server name 'a__b' must not contain '__'"),
        ("a b", ok.clone(), "MCP server name 'a b' may only contain ASCII letters, digits, '_' or '-'"),
        ("docs", json!({ "enabled": true, "command": " " }), "enabled MCP server 'docs' must specify a command"),
        (
            "docs",
            json!({ "command": "", "timeout_secs": 0 }),
            "MCP server 'docs' timeout_secs must be between 1 and 3600",
        ),
        (
            "docs",
            json!({ "command": "", "timeout_secs": 3601 }),
            "MCP server 'docs' timeout_secs must be between 1 and 3600",
        ),
    ] {
        assert_eq!(check(name, server).unwrap_err(), mistake);
    }
    check("my-docs_2", ok).unwrap();
    check("docs", json!({ "command": "", "timeout_secs": 3600 }))
        .expect("a server that is switched off needs no command");
}

/// A server with one tool, "demo". `on_message` handles everything but the start.
fn demo_server(dir: &Path, timeout_secs: u64, on_message: &str) -> McpServerConfig {
    let script = dir.join("server.mjs");
    let start = r#"
import readline from 'node:readline';
import { appendFileSync } from 'node:fs';
const log = line => appendFileSync(process.argv[2], line + '\n');
const reply = (id,result) => console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
let current;
for await (const line of readline.createInterface({input: process.stdin})) {
  const {id,method,params} = JSON.parse(line);
  if (method === 'initialize') reply(id,{protocolVersion:params.protocolVersion,capabilities:{tools:{}},serverInfo:{name:'fixture',version:'1'}});
  if (method === 'tools/list') reply(id,{tools:[{name:'demo',inputSchema:{type:'object'}}]});
"#;
    std::fs::write(&script, format!("{start}{on_message}\n}}\n")).unwrap();
    McpServerConfig {
        enabled: true,
        command: "node".into(),
        args: vec![script.display().to_string(), dir.join("calls.log").display().to_string()],
        env: Default::default(),
        cwd: None,
        timeout_secs,
        allowed_tools: vec![],
        blocked_tools: vec![],
    }
}

fn only(server: McpServerConfig) -> McpConfig {
    McpConfig { servers: [("fixture".into(), server)].into(), ..Default::default() }
}

/// Waits until the server has logged this and nothing else.
async fn logged(dir: &Path, expected: &str) {
    let started = Instant::now();
    loop {
        let log = std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default();
        if log == expected {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{log:?} instead of {expected:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_call_that_is_given_up_is_cancelled_at_the_server_and_not_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = demo_server(
        dir.path(),
        60,
        "  if (method === 'tools/call') { current = id; log('call'); }
  if (method === 'notifications/cancelled') log(params.requestId === current ? params.reason : 'another call');",
    );
    let host = McpHost::new();
    assert_eq!(host.apply_config_sync(only(server.clone())).tools.len(), 1);
    let cancel = CancelToken::new();
    let call = host.call_tool("fixture", "demo", json!({}), None, cancel.clone());
    let stop = async {
        logged(dir.path(), "call\n").await;
        cancel.cancel();
    };
    assert_eq!(tokio::join!(call, stop).0.unwrap_err(), "CANCELLED: MCP tool call cancelled");
    logged(dir.path(), "call\ncancelled\n").await;
    let late = host.call_tool("fixture", "demo", json!({}), None, cancel).await;
    assert_eq!(late.unwrap_err(), "CANCELLED: MCP tool call cancelled");

    server.timeout_secs = 1;
    // The one second is also the limit for the start of node, which a busy machine can miss.
    let started = Instant::now();
    while host.apply_config_sync(only(server.clone())).tools.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(60), "{}", host.status_json());
    }
    let err = host.call_tool("fixture", "demo", json!({}), None, CancelToken::new()).await.unwrap_err();
    assert_eq!(err, "MCP tool 'fixture/demo' timed out after 1s; outcome unknown, not retried");
    logged(dir.path(), "call\ncancelled\ncall\ntimeout\n").await;
    host.shutdown();
}

#[tokio::test]
async fn a_call_ends_when_its_server_is_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let host = McpHost::new();
    host.apply_config_sync(only(demo_server(dir.path(), 60, "  if (method === 'tools/call') log('call');")));
    let call = tokio::spawn({
        let host = host.clone();
        async move { host.call_tool("fixture", "demo", json!({}), None, CancelToken::new()).await }
    });
    logged(dir.path(), "call\n").await;
    host.reconnect_server_sync(Some("fixture")).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(30), call).await.expect("nobody answers this call any more");
    assert_eq!(ended.unwrap().unwrap_err(), "MCP server 'fixture' disconnected during tool call: MCP server shut down");
    host.shutdown();
}

#[tokio::test]
async fn the_last_words_of_a_crashed_server_reach_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let crash = "  if (method === 'tools/call') throw new Error('no such table: users');";
    let host = McpHost::new();
    assert_eq!(host.apply_config_sync(only(demo_server(dir.path(), 60, crash))).tools.len(), 1);
    let err = host.call_tool("fixture", "demo", json!({}), None, CancelToken::new()).await.unwrap_err();
    let reason = "MCP server 'fixture' disconnected during tool call: stdout EOF; stderr: ";
    assert!(err.starts_with(reason) && err.contains("no such table: users"), "{err}");

    // The same for a server that never gets up.
    let mut server = demo_server(dir.path(), 60, "");
    server.args = vec![dir.path().join("no-such-file.mjs").display().to_string()];
    host.apply_config_sync(only(server));
    let status = host.status_json().to_string();
    assert!(status.contains("Cannot find module") && status.contains("no-such-file.mjs"), "{status}");
    host.shutdown();
}

#[tokio::test]
async fn the_list_of_tools_keeps_its_bytes_until_a_server_has_other_tools() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":false}"#).unwrap();

    let mut store_cfg = StoreConfig::new(dir.path().join("store"));
    store_cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(store_cfg).unwrap();

    let mut servers = BTreeMap::new();
    // Deliberately include both "a" and "a-b" to verify (server, tool) ordering rather than raw ASCII.
    servers.insert("a-b".to_owned(), make_server("t2", "ab", Some(&state_file)));
    servers.insert("a".to_owned(), make_server("t1", "a", Some(&state_file)));

    let host = McpHost::new();
    let snap1 = host.apply_config_sync(McpConfig { servers, ..Default::default() });

    let names1: Vec<String> = snap1.tool_schema_values.iter().map(|v| v["name"].as_str().unwrap().to_owned()).collect();
    assert!(names1.contains(&qualify_mcp_tool_name("a", "echo")));
    assert!(names1.contains(&qualify_mcp_tool_name("a-b", "ping")));
    // All "a" tools must precede all "a-b" tools.
    let last_a = names1.iter().rposition(|n| n.starts_with("mcp__a__")).unwrap();
    let first_ab = names1.iter().position(|n| n.starts_with("mcp__a-b__")).unwrap();
    assert!(last_a < first_ab, "expected mcp__a__* before mcp__a-b__*: {names1:?}");

    let bytes1 = serde_json::to_vec(&snap1.tool_schema_values).unwrap();
    let statuses1 = host.statuses();
    let pid_a_1 = statuses1.iter().find(|s| s.name == "a").unwrap().pid.unwrap();
    let pid_ab_1 = statuses1.iter().find(|s| s.name == "a-b").unwrap().pid.unwrap();
    assert!(is_process_alive(pid_a_1));
    assert!(is_process_alive(pid_ab_1));

    // Call echo + screenshot (image -> Store blob -> ToolImage).
    let echo_out =
        host.call_tool("a", "echo", json!({"text": "hello"}), Some(&store), CancelToken::new()).await.unwrap();
    assert!(!echo_out.is_error);
    assert!(echo_out.output.contains("echo:t1:hello"));
    assert!(echo_out.output.contains("[structuredContent]"));

    let shot_out = host.call_tool("a", "screenshot", json!({}), Some(&store), CancelToken::new()).await.unwrap();
    assert!(!shot_out.is_error);
    assert_eq!(shot_out.images.len(), 1);
    assert_eq!(shot_out.images[0].width, 1);
    assert_eq!(shot_out.images[0].height, 1);

    // Flip reverseOrder: server now returns tools and schema keys in reversed order,
    // but same logical tool set -> serialized tool table must remain byte-for-byte identical.
    std::fs::write(&state_file, r#"{"reverseOrder":true,"extraTool":false}"#).unwrap();
    let snap2 = host.reconnect_server_sync(Some("a")).unwrap();
    let bytes2 = serde_json::to_vec(&snap2.tool_schema_values).unwrap();
    assert_eq!(bytes1, bytes2, "tool table bytes must remain identical across unchanged reconnect");
    assert_eq!(snap1.catalog_fingerprint, snap2.catalog_fingerprint);

    // Force disconnect by crashing server "a", verify status shows Disconnected, then reconnect.
    let crash_res = host.call_tool("a", "crash", json!({}), Some(&store), CancelToken::new()).await;
    assert!(crash_res.is_err(), "mid-call crash must fail without replay");
    let st_after_crash = host.statuses();
    let st_a = st_after_crash.iter().find(|s| s.name == "a").unwrap();
    assert_eq!(st_a.state, McpConnectionState::Disconnected);

    // Auto-reconnect on next call_tool when idle-disconnected.
    let ping_after = host.call_tool("a", "ping", json!({}), Some(&store), CancelToken::new()).await.unwrap();
    assert!(ping_after.output.contains("pong:t1:a"));

    // Now add a new tool in state file and reconnect -> tool table MUST change.
    std::fs::write(&state_file, r#"{"reverseOrder":false,"extraTool":true}"#).unwrap();
    let snap3 = host.reconnect_server_sync(Some("a")).unwrap();
    let bytes3 = serde_json::to_vec(&snap3.tool_schema_values).unwrap();
    assert_ne!(bytes1, bytes3, "tool table must change when server tool list changes");
    assert!(snap3.tools.iter().any(|tool| tool.qualified_name == qualify_mcp_tool_name("a", "extra_op")));

    assert_eq!(host.tool_info("mcp__a__ping").unwrap().read_only_hint, Some(true));
    assert!(host.tool_info("mcp__a__pin").is_none());

    let pid_a_now = host.statuses().iter().find(|s| s.name == "a").unwrap().pid.unwrap();
    let mut config = host.config();
    config.servers.get_mut("a").unwrap().enabled = false;
    host.apply_config_sync(config);
    assert!(!is_process_alive(pid_a_now));
    let err = host.call_tool("a", "ping", json!({}), None, CancelToken::new()).await.unwrap_err();
    assert_eq!(err, "MCP server 'a' is disabled");

    // Shutdown must terminate all child processes.
    host.shutdown();
    assert!(!is_process_alive(pid_ab_1));
}
