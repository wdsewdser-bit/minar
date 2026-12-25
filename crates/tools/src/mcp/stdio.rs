//! Starts a server, reads its pipes and asks for its tools.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::connection::{CallFailure, LiveStdioConnection, PipeThread, Wire};
use super::{normalize_input_schema, qualify_mcp_tool_name, McpServerConfig, McpToolInfo, MCP_PROTOCOL_VERSION};
use crate::process_tree::{spawn_tree_with_hooks, ProcessControlHooks, SpawnTreeOutcome};

const MAX_STDERR_LINES: usize = 64;
const MAX_TOOLS_LIST_PAGES: usize = 32;
const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Lines that wait for a server which does not read its stdin.
const STDIN_QUEUE_LINES: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BoundedLine {
    Eof,
    Line,
    Oversized,
}

/// Reads one line into `buf`. A line with more than `max_bytes` before its newline is not read to its end: `buf`
/// gets the first `max_bytes`, and what follows comes with the next call.
pub(super) fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    reader.take(max_bytes as u64 + 1).read_until(b'\n', buf)?;
    if buf.is_empty() {
        return Ok(BoundedLine::Eof);
    }
    if buf.ends_with(b"\n") || buf.len() <= max_bytes {
        return Ok(BoundedLine::Line);
    }
    buf.truncate(max_bytes);
    Ok(BoundedLine::Oversized)
}

/// Reads one line of stderr; of a line that is too long it keeps the start. `false` at the end of the stream.
pub(super) fn read_stderr_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<bool> {
    match read_line_bounded(reader, buf, MAX_STDERR_LINE_BYTES)? {
        BoundedLine::Eof => return Ok(false),
        BoundedLine::Line => {}
        BoundedLine::Oversized => {
            reader.skip_until(b'\n')?;
            buf.extend_from_slice(b" [truncated]");
        }
    }
    Ok(true)
}

/// Starts a server and learns its tools. `cancelled` says that nobody wants this connection any more.
pub(super) fn connect_stdio_server(
    server_name: &str,
    cfg: &McpServerConfig,
    cancelled: &impl Fn() -> bool,
) -> Result<LiveStdioConnection, String> {
    // If a step fails, the drop of the connection ends the server.
    let mut conn = start(server_name, cfg)?;
    conn.instructions = initialize(&conn, cancelled)?;
    conn.tools = list_tools(server_name, &conn, cancelled)?;
    Ok(conn)
}

fn server_command(cfg: &McpServerConfig) -> Command {
    // Later keys win in `envs`, and Windows ignores their case.
    let path = cfg.env.iter().rfind(|(key, _)| key.eq_ignore_ascii_case("PATH"));
    let path = path.map(|(_, dirs)| std::ffi::OsStr::new(dirs));
    let program = harness_process::resolve_program(cfg.command.trim(), path);
    let mut cmd = harness_process::command(program);
    cmd.args(&cfg.args);
    cmd.envs(&cfg.env);
    if let Some(cwd) = cfg.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

/// Starts the process and one thread for each of its pipes.
fn start(server_name: &str, cfg: &McpServerConfig) -> Result<LiveStdioConnection, String> {
    let outcome = spawn_tree_with_hooks(&mut server_command(cfg), &ProcessControlHooks::default())
        .map_err(|e| format!("failed to spawn '{}': {e}", cfg.command))?;
    let (mut child, job) = match outcome {
        SpawnTreeOutcome::InJob { child, job } => (child, Some(job)),
        SpawnTreeOutcome::DegradedToolHelp { child, warning } => {
            eprintln!("[mcp-host] {server_name}: {warning}");
            (child, None)
        }
    };
    let mut stdin = child.stdin.take().ok_or("missing stdin pipe")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("missing stdout pipe")?);
    let stderr = BufReader::new(child.stderr.take().ok_or("missing stderr pipe")?);
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<String>(STDIN_QUEUE_LINES);
    let wire = Arc::new(Wire::new(stdin_tx));
    let stderr_open = Arc::new(AtomicBool::new(true));

    let shared = Arc::clone(&wire);
    let writer = PipeThread::spawn(format!("mcp-stdin-{server_name}"), move || {
        while let Some(line) = stdin_rx.blocking_recv() {
            if let Err(err) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
                shared.end(format!("stdin write failed: {err}"));
                break;
            }
        }
    })?;
    let (shared, open) = (Arc::clone(&wire), Arc::clone(&stderr_open));
    let stderr_reader = PipeThread::spawn(format!("mcp-stderr-{server_name}"), move || {
        keep_last_lines(stderr, &shared);
        open.store(false, Ordering::Release);
    })?;
    let shared = Arc::clone(&wire);
    let stdout_reader = PipeThread::spawn(format!("mcp-stdout-{server_name}"), move || {
        shared.end(read_messages(stdout, &shared));
        // Let the other thread read the last words first. A grandchild may keep stderr open, hence the limit.
        let patience = Instant::now() + Duration::from_millis(500);
        while stderr_open.load(Ordering::Acquire) && Instant::now() < patience {
            std::thread::sleep(Duration::from_millis(5));
        }
        shared.fail_pending(&shared.end_reason().unwrap_or_else(|| "MCP server disconnected".to_owned()));
    })?;
    Ok(LiveStdioConnection::new(cfg.clone(), child, job, wire, vec![writer, stdout_reader, stderr_reader]))
}

fn keep_last_lines(mut stderr: impl BufRead, wire: &Wire) {
    let mut raw = Vec::new();
    while let Ok(true) = read_stderr_line(&mut stderr, &mut raw) {
        let text = String::from_utf8_lossy(&raw);
        if !text.trim().is_empty() {
            let mut lines = wire.stderr.lock().expect("stderr");
            if lines.len() >= MAX_STDERR_LINES {
                lines.pop_front();
            }
            lines.push_back(text.trim().to_owned());
        }
    }
}

/// Reads what the server sends until its stdout ends, and returns why it ended.
fn read_messages(mut stdout: impl BufRead, wire: &Wire) -> String {
    let mut raw = Vec::new();
    loop {
        match read_line_bounded(&mut stdout, &mut raw, MAX_MCP_LINE_BYTES) {
            Ok(BoundedLine::Line) => receive(&String::from_utf8_lossy(&raw), wire),
            Ok(BoundedLine::Eof) => return "stdout EOF".to_owned(),
            Ok(BoundedLine::Oversized) => {
                return format!("stdout line exceeded maximum size limit ({MAX_MCP_LINE_BYTES} bytes)");
            }
            Err(err) => return format!("stdout read error: {err}"),
        }
    }
}

/// One line of the server: the reply to a request of ours, or a message of its own.
fn receive(line: &str, wire: &Wire) {
    let Ok(mut message) = serde_json::from_str::<Value>(line.trim()) else {
        return;
    };
    let id = message.get("id").filter(|id| !id.is_null());
    if let Some(method) = message.get("method") {
        // A request has an id, which goes back as it came. Only `ping` has an answer here.
        if let Some(id) = id {
            let reply = if method == "ping" {
                json!({ "jsonrpc": "2.0", "id": id, "result": {} })
            } else {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } })
            };
            let _ = wire.queue(format!("{reply}\n"));
        }
        return;
    }
    if let Some(id) = id.and_then(Value::as_u64) {
        let reply = match message.get("error").filter(|error| !error.is_null()) {
            Some(error) => Err(CallFailure::Rpc(rpc_error_text(error))),
            None => Ok(message.get_mut("result").map(Value::take).unwrap_or_default()),
        };
        wire.reply(id, reply);
    }
}

fn rpc_error_text(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
    let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown MCP error");
    match error.get("data").filter(|data| !data.is_null()) {
        Some(data) => format!("MCP RPC error {code}: {message} ({data})"),
        None => format!("MCP RPC error {code}: {message}"),
    }
}

/// Greets the server. The result is what it tells the model about itself.
fn initialize(conn: &LiveStdioConnection, cancelled: &impl Fn() -> bool) -> Result<Option<String>, String> {
    let params = json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": "harness", "version": env!("CARGO_PKG_VERSION") }
    });
    let answer =
        conn.request_blocking("initialize", &params, cancelled).map_err(|e| format!("MCP initialize failed: {e}"))?;
    conn.notify("notifications/initialized", None).map_err(|e| format!("MCP notifications/initialized failed: {e}"))?;
    let instructions = answer.get("instructions").and_then(Value::as_str).map(str::trim);
    Ok(instructions.filter(|text| !text.is_empty()).map(str::to_owned))
}

/// The tools that the configuration allows, sorted by name.
fn list_tools(
    server_name: &str,
    conn: &LiveStdioConnection,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<McpToolInfo>, String> {
    let mut tools = Vec::new();
    let mut params = json!({});
    for _ in 0..MAX_TOOLS_LIST_PAGES {
        let page = conn
            .request_blocking("tools/list", &params, cancelled)
            .map_err(|e| format!("MCP tools/list failed: {e}"))?;
        let listed = page.get("tools").and_then(Value::as_array).into_iter().flatten();
        tools.extend(
            listed.filter_map(|tool| tool_info(server_name, tool)).filter(|tool| conn.config.allows_tool(&tool.name)),
        );
        match page.get("nextCursor").and_then(Value::as_str).map(str::trim).filter(|cursor| !cursor.is_empty()) {
            Some(cursor) => params = json!({ "cursor": cursor }),
            None => break,
        }
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools.dedup_by(|a, b| a.name == b.name);
    Ok(tools)
}

fn tool_info(server: &str, tool: &Value) -> Option<McpToolInfo> {
    let name = tool.get("name")?.as_str()?;
    let hint = |key: &str| tool.get("annotations")?.get(key)?.as_bool();
    let schema = tool.get("inputSchema").or_else(|| tool.get("parameters"));
    Some(McpToolInfo {
        server: server.to_owned(),
        name: name.to_owned(),
        qualified_name: qualify_mcp_tool_name(server, name),
        description: tool.get("description").and_then(Value::as_str).unwrap_or("").to_owned(),
        input_schema: normalize_input_schema(schema.unwrap_or(&Value::Null)),
        read_only_hint: hint("readOnlyHint"),
        destructive_hint: hint("destructiveHint"),
    })
}
