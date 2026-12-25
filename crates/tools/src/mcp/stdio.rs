//! Starts a server, reads its pipes and asks for its tools.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::connection::{CallFailure, LiveStdioConnection, McpRpcError, PendingReply};
use super::{normalize_input_schema, qualify_mcp_tool_name, McpServerConfig, McpToolInfo, MCP_PROTOCOL_VERSION};
use crate::process_tree::{spawn_tree_with_hooks, ProcessControlHooks, SpawnTreeOutcome};

const MAX_STDERR_LINES: usize = 64;

const MAX_TOOLS_LIST_PAGES: usize = 32;

const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;

pub(super) const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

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

pub(super) fn connect_stdio_server(
    server_name: &str,
    cfg: &McpServerConfig,
    cancelled: &impl Fn() -> bool,
) -> Result<LiveStdioConnection, String> {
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

    let outcome = spawn_tree_with_hooks(&mut cmd, &ProcessControlHooks::default())
        .map_err(|e| format!("failed to spawn '{}': {e}", cfg.command))?;

    let (mut child, job) = match outcome {
        SpawnTreeOutcome::InJob { child, job } => (child, Some(job)),
        SpawnTreeOutcome::DegradedToolHelp { child, warning } => {
            eprintln!("[mcp-host] {server_name}: {warning}");
            (child, None)
        }
    };

    let pid = child.id();
    let stdin = child.stdin.take().ok_or_else(|| "missing stdin pipe".to_owned())?;
    let stdout = child.stdout.take().ok_or_else(|| "missing stdout pipe".to_owned())?;
    let stderr = child.stderr.take().ok_or_else(|| "missing stderr pipe".to_owned())?;

    let alive = Arc::new(AtomicBool::new(true));
    let disconnect_reason = Arc::new(Mutex::new(None));
    let pending: Arc<Mutex<HashMap<u64, PendingReply>>> = Arc::new(Mutex::new(HashMap::new()));
    let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

    let (stdin_tx_raw, mut stdin_rx) = tokio::sync::mpsc::channel::<String>(256);
    let stdin_tx = Arc::new(Mutex::new(Some(stdin_tx_raw)));

    let (writer_done_tx, writer_done_rx) = mpsc::sync_channel::<()>(0);
    let writer_alive = Arc::clone(&alive);
    let writer_reason = Arc::clone(&disconnect_reason);
    let writer_thread = std::thread::Builder::new()
        .name(format!("mcp-stdin-{server_name}"))
        .spawn(move || {
            let _done = writer_done_tx;
            let mut stdin = stdin;
            while let Some(line) = stdin_rx.blocking_recv() {
                if let Err(err) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
                    let mut reason = writer_reason.lock().expect("disconnect_reason");
                    if reason.is_none() {
                        *reason = Some(format!("stdin write failed: {err}"));
                    }
                    writer_alive.store(false, Ordering::Release);
                    break;
                }
            }
        })
        .map_err(|e| format!("failed to spawn stdin writer thread: {e}"))?;

    let (stderr_done_tx, stderr_done_rx) = mpsc::sync_channel::<()>(0);
    let stderr_buf = Arc::clone(&stderr_lines);
    let stderr_open = Arc::new(AtomicBool::new(true));
    let stderr_ends = Arc::clone(&stderr_open);
    let stderr_thread = std::thread::Builder::new()
        .name(format!("mcp-stderr-{server_name}"))
        .spawn(move || {
            let _done = stderr_done_tx;
            let mut reader = BufReader::new(stderr);
            let mut raw = Vec::new();
            loop {
                match read_stderr_line(&mut reader, &mut raw) {
                    Ok(false) | Err(_) => break,
                    Ok(true) => {
                        let line = String::from_utf8_lossy(&raw).trim().to_owned();
                        if !line.is_empty() {
                            let mut q = stderr_buf.lock().expect("stderr_lines");
                            if q.len() >= MAX_STDERR_LINES {
                                q.pop_front();
                            }
                            q.push_back(line);
                        }
                    }
                }
            }
            stderr_ends.store(false, Ordering::Release);
        })
        .map_err(|e| format!("failed to spawn stderr reader thread: {e}"))?;

    let (stdout_done_tx, stdout_done_rx) = mpsc::sync_channel::<()>(0);
    let stdout_stdin_tx = Arc::clone(&stdin_tx);
    let stdout_alive = Arc::clone(&alive);
    let stdout_reason = Arc::clone(&disconnect_reason);
    let stdout_pending = Arc::clone(&pending);
    let stdout_thread = std::thread::Builder::new()
        .name(format!("mcp-stdout-{server_name}"))
        .spawn(move || {
            let _done = stdout_done_tx;
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                match read_line_bounded(&mut reader, &mut raw, MAX_MCP_LINE_BYTES) {
                    Ok(BoundedLine::Eof) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some("stdout EOF".to_owned());
                        }
                        break;
                    }
                    Ok(BoundedLine::Oversized) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason =
                                Some(format!("stdout line exceeded maximum size limit ({MAX_MCP_LINE_BYTES} bytes)"));
                        }
                        break;
                    }
                    Err(err) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some(format!("stdout read error: {err}"));
                        }
                        break;
                    }
                    Ok(BoundedLine::Line) => {
                        let text = String::from_utf8_lossy(&raw);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        // Server-to-client request: echo the raw id; answer ping, reject the rest.
                        if let Some(method) = msg.get("method") {
                            if let Some(id) = msg.get("id").filter(|v| !v.is_null()) {
                                let resp = if method == "ping" {
                                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                                } else {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": -32601, "message": "Method not found" }
                                    })
                                };
                                if let Ok(mut s) = serde_json::to_string(&resp) {
                                    s.push('\n');
                                    let tx_opt = stdout_stdin_tx.lock().expect("stdin_tx").clone();
                                    if let Some(tx) = tx_opt {
                                        let _ = tx.try_send(s);
                                    }
                                }
                            }
                            continue;
                        }
                        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                            let waiter = stdout_pending.lock().expect("pending").remove(&id);
                            if let Some(tx) = waiter {
                                if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                                    let err = McpRpcError {
                                        code: err_obj.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                                        message: err_obj
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("unknown MCP error")
                                            .to_owned(),
                                        data: err_obj.get("data").cloned(),
                                    };
                                    tx.send(Err(CallFailure::Rpc(err)));
                                } else {
                                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                    tx.send(Ok(result));
                                }
                            }
                        }
                    }
                }
            }
            stdout_alive.store(false, Ordering::Release);
            // Let the other thread read the last words first. A grandchild may keep stderr open, hence the limit.
            let patience = Instant::now() + Duration::from_millis(500);
            while stderr_open.load(Ordering::Acquire) && Instant::now() < patience {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut p = stdout_pending.lock().expect("pending");
            let reason = stdout_reason
                .lock()
                .expect("disconnect_reason")
                .clone()
                .unwrap_or_else(|| "MCP server disconnected".to_owned());
            for (_, tx) in p.drain() {
                tx.send(Err(CallFailure::Disconnected(reason.clone())));
            }
        })
        .map_err(|e| format!("failed to spawn stdout reader thread: {e}"))?;

    let mut conn = LiveStdioConnection {
        config: cfg.clone(),
        pid,
        next_id: AtomicU64::new(1),
        alive,
        torn_down: AtomicBool::new(false),
        disconnect_reason,
        pending,
        stdin_tx,
        child: Mutex::new(Some(child)),
        job: Mutex::new(job),
        stderr_lines,
        threads: Mutex::new(vec![
            (writer_thread, writer_done_rx),
            (stdout_thread, stdout_done_rx),
            (stderr_thread, stderr_done_rx),
        ]),
        tools: Vec::new(),
        instructions: None,
    };

    let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
    let init_res = match conn.call_blocking(
        "initialize",
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "harness",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }),
        timeout,
        cancelled,
    ) {
        Ok(v) => v,
        Err(e) => {
            conn.teardown();
            return Err(format!("MCP initialize failed: {e}"));
        }
    };

    conn.instructions = init_res
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Err(e) = conn.send_notification_blocking("notifications/initialized", None, timeout, cancelled) {
        conn.teardown();
        return Err(format!("MCP notifications/initialized failed: {e}"));
    }

    let mut discovered = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_TOOLS_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = match conn.call_blocking("tools/list", params, timeout, cancelled) {
            Ok(v) => v,
            Err(e) => {
                conn.teardown();
                return Err(format!("MCP tools/list failed: {e}"));
            }
        };
        if let Some(arr) = page.get("tools").and_then(Value::as_array) {
            for item in arr {
                let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !cfg.allows_tool(raw_name) {
                    continue;
                }
                let description = item.get("description").and_then(Value::as_str).unwrap_or("").to_owned();
                let input_schema = item
                    .get("inputSchema")
                    .or_else(|| item.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                let annotations = item.get("annotations");
                let read_only_hint = annotations.and_then(|a| a.get("readOnlyHint")).and_then(Value::as_bool);
                let destructive_hint = annotations.and_then(|a| a.get("destructiveHint")).and_then(Value::as_bool);
                discovered.push(McpToolInfo {
                    server: server_name.to_owned(),
                    name: raw_name.to_owned(),
                    qualified_name: qualify_mcp_tool_name(server_name, raw_name),
                    description,
                    input_schema: normalize_input_schema(&input_schema),
                    read_only_hint,
                    destructive_hint,
                });
            }
        }
        cursor =
            page.get("nextCursor").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }

    discovered.sort_by(|a, b| a.name.cmp(&b.name));
    discovered.dedup_by(|a, b| a.name == b.name);
    conn.tools = discovered;
    Ok(conn)
}
