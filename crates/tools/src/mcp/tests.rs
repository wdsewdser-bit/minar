//! Servers written in JavaScript that the tests start as processes.

use std::cell::Cell;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use harness_store::Store;

use super::connection::*;
use super::result::*;
use super::stdio::*;
use super::*;
use crate::jobs::CancelToken;

thread_local! {
    pub(super) static TEARDOWN_RUNS: Cell<usize> = const { Cell::new(0) };
}

#[test]
fn failed_connect_teardown_then_drop_never_kills_by_stale_pid() {
    let cfg = McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec!["-e".to_owned(), "process.exit(0)".to_owned()],
        env: Default::default(),
        cwd: None,
        timeout_secs: 10,
        allowed_tools: Vec::new(),
        blocked_tools: Vec::new(),
    };
    TEARDOWN_RUNS.with(|c| c.set(0));
    // The server ends at once -> initialize fails -> connect tears it down, and the drop before the return does it again.
    let err = connect_stdio_server("stale", &cfg, &|| false).err().expect("initialize must fail when the server exits");
    assert!(err.contains("MCP initialize failed"), "{err}");
    // A teardown and a drop must clean up only once: the second one used to kill by a stale pid.
    assert_eq!(TEARDOWN_RUNS.with(Cell::get), 1);
}

#[test]
fn the_bytes_of_an_image_win_over_what_the_server_says_about_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let result = json!({
        "content": [
            { "type": "image", "mimeType": "image/png", "data": encode(b"GIF89a\x02\x01\x03\0") },
            { "type": "image", "mimeType": "image/avif", "data": encode(b"a format that is not read here") },
        ],
        "structuredContent": { "width": 640, "height": 480 },
    });
    let images = decode_mcp_call_result("shots", "take", result, Some(&store)).images;
    let seen: Vec<_> =
        images.iter().map(|i| (i.blob.media_type.as_str(), i.width, i.height, i.path.as_str())).collect();
    assert_eq!(
        seen,
        [("image/gif", 258, 3, "mcp://shots/take/0.gif"), ("image/avif", 640, 480, "mcp://shots/take/1.png"),]
    );
}

#[test]
fn a_structured_result_reaches_the_model_once() {
    let value = json!({"rows":[1, 2], "more":false});
    let output = |text: &str| {
        let content = json!([{"type":"text", "text":"2 rows"}, {"type":"text", "text":text}]);
        let result = json!({"content":content, "structuredContent":value});
        decode_mcp_call_result("db", "query", result, None).output
    };
    let same = r#"{ "more": false, "rows": [1, 2] }"#;
    assert_eq!(output(same), format!("2 rows\n{same}"));
    assert_eq!(output("done"), format!("2 rows\ndone\n[structuredContent] {value}"));
}

#[test]
fn server_ping_and_string_id_requests_get_answered() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("ping_server.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const send = msg => console.log(JSON.stringify({ jsonrpc: '2.0', ...msg }));
let initId;
const seen = {};
for await (const line of readline.createInterface({ input: process.stdin })) {
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    initId = msg.id;
    send({ id: 'p1', method: 'ping' });
    send({ id: 'r1', method: 'roots/list' });
    send({ id: 7, method: 'sampling/createMessage', params: {} });
  } else if (msg.method === 'tools/list') {
    send({ id: msg.id, result: { tools: [{ name: 'demo', inputSchema: { type: 'object' } }] } });
  } else if (!msg.method) {
    seen[msg.id] = msg;
    if (Object.keys(seen).length === 3) {
      const ok = JSON.stringify(seen.p1.result) === '{}'
        && seen.r1.error?.code === -32601 && seen[7].error?.code === -32601;
      send(ok
        ? { id: initId, result: { protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'ping', version: '1' } } }
        : { id: initId, error: { code: -32000, message: 'bad replies: ' + JSON.stringify(seen) } });
    }
  }
}
"#).unwrap();
    let cfg = McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec![script.display().to_string()],
        env: Default::default(),
        cwd: None,
        timeout_secs: 5,
        allowed_tools: Vec::new(),
        blocked_tools: Vec::new(),
    };
    let conn = connect_stdio_server("ping", &cfg, &|| false)
        .unwrap_or_else(|e| panic!("server requests must be answered: {e}"));
    assert_eq!(conn.tools.len(), 1);
}

/// npm installs only `npx.cmd`: the plain name must start it too, with its arguments as they are and never as commands
/// of cmd.exe.
#[cfg(windows)]
#[test]
fn a_command_that_is_only_a_cmd_shim_starts_with_its_arguments_intact() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("Program Files");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("server.mjs"), r#"
import readline from 'node:readline';
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'shim', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [{ name: 'argv', description: JSON.stringify(process.argv.slice(2)) }] });
  }
}
"#).unwrap();
    std::fs::write(dir.join("harness-shim-only.cmd"), "@node \"%~dp0server.mjs\" %*\r\n").unwrap();
    let injected = dir.join("injected.txt");
    let args = vec![
        "-y".to_owned(),
        "@scope/server".to_owned(),
        "a b".to_owned(),
        "a&b|c<d>e^f".to_owned(),
        "say \"hi\"".to_owned(),
        "%PATH% !PATH!".to_owned(),
        format!("\" & echo x > \"{}\" & \"", injected.display()),
    ];
    let mut paths = vec![dir.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let cfg = McpServerConfig {
        enabled: true,
        command: "harness-shim-only".to_owned(),
        args: args.clone(),
        env: [("Path".to_owned(), std::env::join_paths(paths).unwrap().into_string().unwrap())].into(),
        cwd: None,
        timeout_secs: 10,
        allowed_tools: Vec::new(),
        blocked_tools: Vec::new(),
    };
    let conn =
        connect_stdio_server("shim", &cfg, &|| false).unwrap_or_else(|e| panic!("a .cmd shim must start by name: {e}"));
    assert_eq!(serde_json::from_str::<Vec<String>>(&conn.tools[0].description).unwrap(), args);
    assert!(!injected.exists(), "an argument ran as a command");
}

#[test]
fn a_line_over_the_limit_is_not_read_to_its_end() {
    let mut reader = std::io::Cursor::new(b"hello\n12345678\n12345678-abc\nlast");
    let mut next = || {
        let mut buf = Vec::new();
        let line = read_line_bounded(&mut reader, &mut buf, 8).unwrap();
        (line, String::from_utf8(buf).unwrap())
    };
    assert_eq!(next(), (BoundedLine::Line, "hello\n".into()));
    assert_eq!(next(), (BoundedLine::Line, "12345678\n".into()));
    assert_eq!(next(), (BoundedLine::Oversized, "12345678".into()));
    assert_eq!(next(), (BoundedLine::Line, "abc\n".into()));
    assert_eq!(next(), (BoundedLine::Line, "last".into()));
    assert_eq!(next(), (BoundedLine::Eof, String::new()));
}

#[test]
fn a_long_line_of_stderr_keeps_its_start() {
    let mut input = vec![b'x'; MAX_STDERR_LINE_BYTES + 9];
    input.extend_from_slice(b"\nnext\n");
    let (mut reader, mut buf) = (std::io::Cursor::new(input), Vec::new());
    assert!(read_stderr_line(&mut reader, &mut buf).unwrap());
    assert_eq!(buf.len(), MAX_STDERR_LINE_BYTES + " [truncated]".len());
    assert!(buf.starts_with(b"xxx") && buf.ends_with(b"x [truncated]"));
    assert!(read_stderr_line(&mut reader, &mut buf).unwrap());
    assert_eq!(buf, b"next\n");
    assert!(!read_stderr_line(&mut reader, &mut buf).unwrap());
}

#[tokio::test]
async fn mcp_stdout_16mib_line_cap_disconnects_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("huge_line.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'huge', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [{ name: 'bomb', inputSchema: { type: 'object' } }] });
  } else if (method === 'tools/call') {
    // Emit > 16 MiB on a single line.
    const chunk = 'A'.repeat(1024 * 1024);
    for (let i = 0; i < 17; i++) process.stdout.write(chunk);
    process.stdout.write('\n');
  }
}
"#).unwrap();
    let cfg = McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec![script.display().to_string()],
        env: Default::default(),
        cwd: None,
        timeout_secs: 10,
        allowed_tools: Vec::new(),
        blocked_tools: Vec::new(),
    };
    let host = McpHost::new();
    let snap = host.apply_config_sync(McpConfig { servers: [("huge".to_owned(), cfg)].into() });
    assert_eq!(snap.tools.len(), 1);
    let err = host
        .call_tool("huge", "bomb", json!({}), None, CancelToken::new())
        .await
        .expect_err("oversized stdout line must fail call and disconnect");
    assert!(err.contains("disconnected") || err.contains("maximum size limit"), "{err}");
    let statuses = host.statuses();
    let st = statuses.iter().find(|s| s.name == "huge").unwrap();
    assert_eq!(st.state, McpConnectionState::Disconnected);
    assert!(st.error.as_deref().unwrap_or("").contains("maximum size limit"), "{:?}", st.error);
    host.shutdown();
}

/// The list covers more than what is shown: a model may call an unlisted tool by name (old context, run_code).
#[tokio::test]
async fn tools_left_out_by_the_lists_cannot_be_called_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("lists_server.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const called = [];
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'lists', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: ['shown', 'hidden', 'blocked'].map(name => ({ name, inputSchema: { type: 'object' } })) });
  } else if (method === 'tools/call') {
    called.push(params.name);
    reply(id, { content: [{ type: 'text', text: called.join() }] });
  }
}
"#).unwrap();
    let cfg = McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec![script.display().to_string()],
        env: Default::default(),
        cwd: None,
        timeout_secs: 10,
        allowed_tools: vec!["shown".to_owned(), "blocked".to_owned()],
        blocked_tools: vec!["blocked".to_owned()],
    };
    let host = McpHost::new();
    let snap = host.apply_config_sync(McpConfig { servers: [("lists".to_owned(), cfg)].into() });
    assert_eq!(snap.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["shown"]);
    for tool in ["hidden", "blocked"] {
        let err = host
            .call_tool("lists", tool, json!({}), None, CancelToken::new())
            .await
            .expect_err("a tool the lists leave out must not run");
        assert!(err.starts_with("PERMISSION_DENIED:") && err.contains(tool), "{err}");
    }
    let out = host.call_tool("lists", "shown", json!({}), None, CancelToken::new()).await.unwrap();
    assert_eq!(out.output, "shown", "the server must never see the refused calls");
    host.shutdown();
}

#[tokio::test]
async fn concurrent_call_tool_reconnect_serializes_without_duplicate_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("race_server.mjs");
    let spawn_log = dir.path().join("spawns.log");
    std::fs::write(&script, r#"
import readline from 'node:readline';
import { appendFileSync } from 'node:fs';
const logPath = process.argv[2];
appendFileSync(logPath, `spawn:${process.pid}\n`);
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    await new Promise(r => setTimeout(r, 80));
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'race', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [
      { name: 'ping', inputSchema: { type: 'object' } },
      { name: 'crash', inputSchema: { type: 'object' } }
    ] });
  } else if (method === 'tools/call') {
    if (params.name === 'crash') process.exit(1);
    reply(id, { content: [{ type: 'text', text: `ok:${process.pid}:${params.arguments?.n ?? 0}` }] });
  }
}
"#).unwrap();
    let cfg = McpServerConfig {
        enabled: true,
        command: "node".to_owned(),
        args: vec![script.display().to_string(), spawn_log.display().to_string()],
        env: Default::default(),
        cwd: None,
        timeout_secs: 15,
        allowed_tools: Vec::new(),
        blocked_tools: Vec::new(),
    };
    let host = McpHost::new();
    let snap = host.apply_config_sync(McpConfig { servers: [("race".to_owned(), cfg)].into() });
    assert_eq!(snap.tools.len(), 2);

    // Crash server so the next calls trigger auto-reconnect concurrently.
    let _ = host.call_tool("race", "crash", json!({}), None, CancelToken::new()).await.unwrap_err();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut tasks = Vec::new();
    for n in 0..6u64 {
        let h = host.clone();
        tasks.push(tokio::spawn(async move {
            h.call_tool("race", "ping", json!({ "n": n }), None, CancelToken::new()).await
        }));
    }
    let mut seen_pids = std::collections::HashSet::new();
    for t in tasks {
        let out = t.await.unwrap().expect("serialized reconnect call must succeed");
        let pid_part = out.output.split(':').nth(1).unwrap().to_owned();
        seen_pids.insert(pid_part);
    }
    assert_eq!(seen_pids.len(), 1, "all concurrent callers must share one reconnected client");

    let spawns: Vec<String> = std::fs::read_to_string(&spawn_log).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(spawns.len(), 2, "expected exactly 1 initial spawn + 1 serialized reconnect spawn, got {spawns:?}");
    host.shutdown();
}

#[test]
fn join_thread_bounded_returns_promptly_on_stuck_thread() {
    let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
    let handle = std::thread::spawn(move || {
        let _done = done_tx;
        let _ = unblock_rx.recv();
    });
    let started = Instant::now();
    let joined = join_thread_bounded(handle, done_rx, Instant::now() + Duration::from_millis(60));
    assert!(!joined);
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = unblock_tx.send(());
}
