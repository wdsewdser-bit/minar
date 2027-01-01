//! Servers written in JavaScript that the tests start as processes.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use harness_store::Store;

use super::connection::*;
use super::result::*;
use super::stdio::*;
use super::*;
use crate::jobs::CancelToken;

fn node(args: &[&str]) -> McpServerConfig {
    serde_json::from_value(json!({ "enabled": true, "command": "node", "args": args, "timeout_secs": 60 })).unwrap()
}

/// A server that runs `start` once and `on_message` for every message.
fn scripted(dir: &Path, start: &str, on_message: &str) -> McpServerConfig {
    let script = dir.join("server.mjs");
    let text = format!(
        "import readline from 'node:readline';
const send = message => console.log(JSON.stringify({{ jsonrpc: '2.0', ...message }}));
{start}
for await (const line of readline.createInterface({{ input: process.stdin }})) {{
  const {{ id, method, params, result, error }} = JSON.parse(line);
{on_message}
}}
"
    );
    std::fs::write(&script, text).unwrap();
    node(&[script.to_str().unwrap()])
}

/// A server that has these tools (a list in JavaScript) and runs `on_call` when one is called.
fn with_tools(dir: &Path, start: &str, tools: &str, on_call: &str) -> McpServerConfig {
    let on_message = format!(
        "  if (method === 'initialize') send({{ id, result: {{ protocolVersion: params.protocolVersion }} }});
  if (method === 'tools/list') send({{ id, result: {{ tools: {tools}.map(name => ({{ name }})) }} }});
  if (method === 'tools/call') {{ {on_call} }}"
    );
    scripted(dir, start, &on_message)
}

fn only(name: &str, server: McpServerConfig) -> McpConfig {
    McpConfig { servers: [(name.to_owned(), server)].into(), ..Default::default() }
}

#[test]
fn a_name_tells_the_server_and_the_tool() {
    for (name, parts) in [
        ("mcp__docs__search", Some(("docs", "search"))),
        ("mcp__docs__read__page", Some(("docs", "read__page"))),
        ("mcp__docs__", None),
        ("mcp____search", None),
        ("mcp__docs_search", None),
        ("read", None),
    ] {
        assert_eq!(parse_mcp_tool_name(name), parts, "{name}");
        assert_eq!(is_mcp_tool_name(name), parts.is_some(), "{name}");
    }
    assert!(!is_mcp_tool_name("mcp__harness__read"), "this is a tool of our own");

    for (old, name) in [
        ("mcp__anode_click", "mcp__anode__click"),
        ("mcp__anode__click", "mcp__anode__click"),
        ("mcp__anode_", "mcp__anode_"),
        ("mcp__other_click", "mcp__other_click"),
    ] {
        assert_eq!(restore_legacy_anode_tool_name(old), name, "{old}");
    }
}

#[test]
fn a_server_that_does_not_answer_fails_to_connect() {
    let silent = "setInterval(() => {}, 1000)";
    for (script, timeout_secs, unwanted, reason) in [
        ("process.exit(0)", 60, false, "MCP request 'initialize' failed: "),
        (silent, 60, true, "MCP probe cancelled"),
        (silent, 1, false, "MCP request 'initialize' timed out after 1s"),
    ] {
        let cfg = McpServerConfig { timeout_secs, ..node(&["-e", script]) };
        let err = connect_stdio_server("silent", &cfg, &|| unwanted).err().unwrap();
        assert!(err.starts_with(&format!("MCP initialize failed: {reason}")), "{err}");
    }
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
    let alone = json!({ "content": [{ "type": "image", "data": encode(b"GIF89a\x02\x01\x03\0") }] });
    let output = decode_mcp_call_result("shots", "take", alone, Some(&store)).output;
    assert_eq!(output, "received 1 image(s) from shots/take");
}

#[test]
fn the_model_reads_something_of_every_kind_of_content() {
    let link = json!({ "type": "resource_link", "uri": "file:///a.txt" });
    for (content, output) in [
        (json!([{ "type": "text", "text": "a" }, { "type": "text", "text": "" }, { "text": "b" }]), "a\nb"),
        (json!([{ "type": "image", "mimeType": "image/webp", "data": "?" }]), "[invalid base64 image: image/webp]"),
        (json!([{ "type": "audio", "data": "AAAAAAAA" }]), "[audio omitted: audio/wav, ~6 bytes]"),
        (json!([link]), link.to_string().as_str()),
        (json!([]), "{\"content\":[]}"),
    ] {
        assert_eq!(decode_mcp_call_result("s", "t", json!({ "content": content }), None).output, output);
    }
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
fn a_server_is_greeted_and_its_own_requests_get_answers() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = scripted(
        dir.path(),
        "const answers = {}; let greeting, ready = false;",
        r#"  if (method === 'initialize') {
    greeting = id;
    console.log('no message');
    send({ id: 'p1', method: 'ping' });
    send({ id: 'r1', method: 'roots/list' });
    // Both sides number their requests from 1.
    send({ id: greeting, method: 'sampling/createMessage', params: {} });
  } else if (method === 'notifications/initialized') {
    ready = true;
  } else if (method === 'tools/list') {
    const first = { tools: [{ name: 'b', description: process.cwd() }], nextCursor: 'more' };
    const last = { tools: [{ name: 'a' }, { name: 'b' }], nextCursor: '' };
    send(ready ? { id, error: null, result: params.cursor ? last : first } : { id, error: { message: 'too early' } });
  } else if (method === 'tools/call') {
    send({ id, error: params });
  } else {
    answers[id] = result ?? error.code;
    if (Object.keys(answers).length === 3) send({ id: greeting, result: { instructions: `${JSON.stringify(answers)}\n` } });
  }"#,
    );
    cfg.cwd = Some(format!(" {} ", dir.path().display()));
    let conn = connect_stdio_server("docs", &cfg, &|| false).unwrap();
    assert_eq!(conn.instructions.as_deref(), Some(r#"{"1":-32601,"p1":{},"r1":-32601}"#));
    let schema = json!({ "type": "object", "properties": {} });
    let tools: Vec<_> = conn.tools.iter().map(|tool| (tool.name.as_str(), &tool.input_schema)).collect();
    assert_eq!(tools, [("a", &schema), ("b", &schema)]);
    let cwd = Path::new(&conn.tools[1].description).canonicalize().unwrap();
    assert_eq!(cwd, dir.path().canonicalize().unwrap());

    for (error, text) in [
        (json!({ "code": 7, "message": "no such page", "data": null }), "MCP RPC error 7: no such page"),
        (json!({ "code": 7, "message": "no", "data": { "page": 1 } }), r#"MCP RPC error 7: no ({"page":1})"#),
        (json!({}), "MCP RPC error -32000: unknown MCP error"),
    ] {
        assert_eq!(conn.request_blocking("tools/call", &error, &|| false).unwrap_err(), text);
    }

    conn.teardown();
    // The drop does it again. Its PID may have a new owner then, which must not be killed.
    assert!(conn.process.lock().unwrap().is_none());
    let err = conn.request_blocking("tools/list", &json!({}), &|| false).unwrap_err();
    assert!(err.starts_with("MCP server disconnected: "), "{err}");
}

/// npm installs only `npx.cmd`: the plain name must start it too, with its arguments as they are and never as commands
/// of cmd.exe.
#[cfg(windows)]
#[test]
fn a_command_that_is_only_a_cmd_shim_starts_with_its_arguments_intact() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("Program Files");
    std::fs::create_dir(&dir).unwrap();
    let on_message = "  if (method === 'initialize') send({ id, result: {} });
  if (method === 'tools/list') send({ id, result: { tools: [{ name: 'argv', description: JSON.stringify(process.argv.slice(2)) }] } });";
    let server = scripted(&dir, "", on_message);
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
    let path = std::env::join_paths(paths).unwrap().into_string().unwrap();
    let cfg = McpServerConfig {
        command: "harness-shim-only".to_owned(),
        args: args.clone(),
        env: [("Path".to_owned(), path)].into(),
        ..server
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
async fn an_answer_on_an_endless_line_ends_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let endless = "const part = 'A'.repeat(1024 * 1024); for (let i = 0; i < 17; i++) process.stdout.write(part);";
    let host = McpHost::new();
    host.apply_config_sync(only("huge", with_tools(dir.path(), "", "['bomb']", endless)));
    let err = host.call_tool("huge", "bomb", json!({}), None, CancelToken::new()).await.unwrap_err();
    let reason = "stdout line exceeded maximum size limit (16777216 bytes)";
    assert!(err.starts_with(&format!("MCP server 'huge' disconnected during tool call: {reason}")), "{err}");
    let status = host.statuses().remove(0);
    assert_eq!((status.state, status.error.as_deref()), (McpConnectionState::Disconnected, Some(reason)));
    host.shutdown();
}

/// The list covers more than what is shown: a model may call an unlisted tool by name (old context, run_code).
#[tokio::test]
async fn tools_left_out_by_the_lists_cannot_be_called_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let on_call =
        "called.push(params.name); send({ id, result: { content: [{ type: 'text', text: called.join() }] } });";
    let cfg = McpServerConfig {
        allowed_tools: vec!["shown".to_owned(), "blocked".to_owned()],
        blocked_tools: vec!["blocked".to_owned()],
        ..with_tools(dir.path(), "const called = [];", "['shown', 'hidden', 'blocked']", on_call)
    };
    let host = McpHost::new();
    let snap = host.apply_config_sync(only("lists", cfg));
    assert_eq!(snap.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["shown"]);
    for tool in ["hidden", "blocked"] {
        let err = host.call_tool("lists", tool, json!({}), None, CancelToken::new()).await.unwrap_err();
        assert!(err.starts_with("PERMISSION_DENIED:") && err.contains(tool), "{err}");
    }
    let out = host.call_tool("lists", "shown", json!({}), None, CancelToken::new()).await.unwrap();
    assert_eq!(out.output, "shown", "the server must never see the refused calls");
    host.shutdown();
}

#[tokio::test]
async fn calls_that_find_a_lost_server_share_one_new_connection() {
    let dir = tempfile::tempdir().unwrap();
    let starts = dir.path().join("starts.log");
    // The start takes a moment, so that all calls come while it is not done.
    let start = "import { appendFileSync } from 'node:fs';
appendFileSync(process.argv[2], 'start\\n');
await new Promise(done => setTimeout(done, 80));";
    let on_call = "if (params.name === 'crash') process.exit(1);
  send({ id, result: { content: [{ type: 'text', text: String(process.pid) }] } });";
    let mut cfg = with_tools(dir.path(), start, "['pid', 'crash']", on_call);
    cfg.args.push(starts.display().to_string());
    let host = McpHost::new();
    host.apply_config_sync(only("race", cfg));
    host.call_tool("race", "crash", json!({}), None, CancelToken::new()).await.unwrap_err();

    let calls: Vec<_> = (0..6)
        .map(|_| {
            let host = host.clone();
            tokio::spawn(async move { host.call_tool("race", "pid", json!({}), None, CancelToken::new()).await })
        })
        .collect();
    let mut pids = std::collections::HashSet::new();
    for call in calls {
        pids.insert(call.await.unwrap().unwrap().output);
    }
    assert_eq!(pids.len(), 1, "{pids:?}");
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "start\nstart\n");
    host.shutdown();
}

#[test]
fn a_teardown_does_not_wait_forever_for_a_stuck_thread() {
    let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
    let stuck = PipeThread::spawn("stuck".to_owned(), move || {
        let _ = unblock_rx.recv();
    });
    let started = Instant::now();
    assert!(!stuck.unwrap().join_until(Instant::now() + Duration::from_millis(60)));
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = unblock_tx.send(());
}
