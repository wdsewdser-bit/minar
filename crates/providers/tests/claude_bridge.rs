//! Offline fixture & mock-runner tests for `claude-bridge` (W13b):
//! event parsing, cross-turn continuation, resumeSessionAt rewind, Idle tail-strip, and self-check degradation.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context;

use futures_core::Stream;
use harness_providers::claude_bridge::{
    compute_claude_project_slug, default_claude_bridge_script, normalize_claude_model,
    resolve_claude_transcript_path, resolve_node_bin, restore_mcp_tool_name,
    thinking_level_to_bridge_params, ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner,
    ClaudeStreamParser, ClaudeTurnOptions, SpawnedClaudeBridge, SystemClaudeBridgeRunner,
};
use harness_providers::{BackendControl, SessionBackendFactory};
use harness_types::{
    BackendCommand, BackendEvent, CheckpointId, ModelEvent, OpenSession, ProviderError,
    ProviderId, SessionId, SquashStrategy, ThinkingLevel,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "harness_claude_test_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../bridge/claude/fixtures")
        .join(rel)
}

fn read_fixture(rel: &str) -> String {
    std::fs::read_to_string(fixture_path(rel)).expect("read claude fixture")
}

async fn next_item<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx: &mut Context<'_>| Pin::new(&mut *s).poll_next(cx)).await
}

struct ChannelWriter {
    tx: mpsc::UnboundedSender<String>,
    buf: String,
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let s = String::from_utf8_lossy(data);
        self.buf.push_str(&s);
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim().to_owned();
            self.buf.drain(..=pos);
            if !line.is_empty() {
                let _ = self.tx.send(line);
            }
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    if chunk.is_empty() {
                        return Ok(0);
                    }
                    self.cur = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.cur.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

type HandlerFn = Arc<dyn Fn(&Value, &dyn Fn(Value)) + Send + Sync>;

struct MockClaudeBridgeRunner {
    recorded_rpcs: Arc<Mutex<Vec<Value>>>,
    handler: HandlerFn,
    fail_spawn: Option<String>,
    killed: Arc<AtomicBool>,
}

impl MockClaudeBridgeRunner {
    fn new(handler: HandlerFn) -> Self {
        Self {
            recorded_rpcs: Arc::new(Mutex::new(Vec::new())),
            handler,
            fail_spawn: None,
            killed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            recorded_rpcs: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(|_, _| {}),
            fail_spawn: Some(msg.to_owned()),
            killed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ClaudeBridgeRunner for MockClaudeBridgeRunner {
    fn spawn(
        &self,
        _node_bin: &Path,
        _script_path: &Path,
        _cwd: &Path,
        _env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        if let Some(ref err) = self.fail_spawn {
            return Err(ProviderError::Transport {
                message: err.clone(),
                retryable: false,
            });
        }
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let recorded = Arc::clone(&self.recorded_rpcs);
        let handler = Arc::clone(&self.handler);
        let killed = Arc::clone(&self.killed);

        let out_tx_clone = out_tx.clone();
        let emit = move |v: Value| {
            let mut s = serde_json::to_string(&v).unwrap();
            s.push('\n');
            let _ = out_tx_clone.send(s.into_bytes());
        };
        let out_tx_thread = out_tx.clone();

        std::thread::spawn(move || {
            while let Some(line) = in_rx.blocking_recv() {
                if let Ok(req) = serde_json::from_str::<Value>(&line) {
                    recorded.lock().expect("recorded").push(req.clone());
                    handler(&req, &emit);
                    if matches!(req.get("op").and_then(Value::as_str), Some("shutdown" | "stop")) {
                        let _ = out_tx_thread.send(Vec::new());
                        break;
                    }
                }
            }
        });

        let kill_flag = Arc::clone(&killed);
        let out_tx_kill = out_tx;
        Ok(SpawnedClaudeBridge {
            stdin: Box::new(ChannelWriter { tx: in_tx, buf: String::new() }),
            stdout: Box::new(ChannelReader {
                rx: out_rx,
                cur: Vec::new(),
                pos: 0,
            }),
            kill: Arc::new(move || {
                kill_flag.store(true, Ordering::Release);
                let _ = out_tx_kill.send(Vec::new());
            }),
        })
    }
}

#[test]
fn parses_sanitized_fixtures_including_tools_thinking_usage_and_safe_anchors() {
    // 1. Simple text turn fixture (07-rw-t1.jsonl)
    let rw1 = read_fixture("sanitized/07-rw-t1.jsonl");
    let mut p1 = ClaudeStreamParser::new();
    let mut evs1 = Vec::new();
    for line in rw1.lines() {
        evs1.extend(p1.feed_line(line));
    }
    assert_eq!(p1.claude_session_id(), Some("3f51934c-30cf-4a74-bff0-5a820b22a3b7"));
    assert_eq!(p1.safe_rewind_anchor(), Some("a3fcc5b7-eae5-469f-ae82-56d7307eb297"));
    assert!(evs1.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "OK")));
    let u1 = evs1.iter().find_map(|e| match e {
        Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
        _ => None,
    }).expect("usage in 07-rw-t1");
    assert_eq!(u1.input_tokens, 2);
    assert_eq!(u1.output_tokens, 4);
    assert_eq!(u1.cache_write_tokens, 7830);
    assert!(u1.cache_write_known);
    assert_eq!(u1.cache_write_1h_tokens, Some(7830));
    assert_eq!(u1.quota_bucket_id.as_ref().map(|q| q.as_str()), Some("claude:weekly"));
    assert!(evs1.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop")));

    // 2. Tool use/result boundary fixture (12-tt-t1-tool.jsonl)
    // Ensure open tool_use UUID (cd29dc0a-...) is NOT captured as safe_rewind_anchor!
    let tt1 = read_fixture("sanitized/12-tt-t1-tool.jsonl");
    let mut p2 = ClaudeStreamParser::new();
    let mut evs2 = Vec::new();
    for line in tt1.lines() {
        evs2.extend(p2.feed_line(line));
    }
    assert!(!evs2.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref })
        if backend_checkpoint_ref == "cd29dc0a-56cc-406c-82e8-bb2158e2443b"
    )), "unclosed tool_use assistant UUID must NEVER become a safe rewind anchor");
    assert_eq!(p2.safe_rewind_anchor(), Some("794f9bef-3486-4eed-be38-fc153b679671"));
    assert!(evs2.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ToolCall { .. })))));
    assert!(evs2.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")));

    // 3. Thinking fixture (01-think-t1.jsonl)
    let th1 = read_fixture("sanitized/01-think-t1.jsonl");
    let mut p3 = ClaudeStreamParser::new();
    let mut evs3 = Vec::new();
    for line in th1.lines() {
        evs3.extend(p3.feed_line(line));
    }
    assert!(evs3.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")));
    assert_eq!(p3.safe_rewind_anchor(), Some("b28931f9-ead2-4b96-8d12-f3484aa99100"));
}

#[test]
fn helpers_slug_model_and_thinking_mapping_are_consistent() {
    assert_eq!(normalize_claude_model("claude/haiku"), "haiku");
    assert_eq!(normalize_claude_model("claude/fable"), "claude-fable-5-2");
    assert_eq!(normalize_claude_model("claude-haiku-5-5"), "claude-haiku-5-5");
    assert_eq!(restore_mcp_tool_name("mcp__harness__write"), "write");
    assert_eq!(restore_mcp_tool_name("other_tool"), "other_tool");
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::XHigh), (Some("high"), Some(8192)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::XHigh), (Some("max"), Some(16384)));

    let tmp = TempDir::new("slug");
    let slug = compute_claude_project_slug(&tmp.path);
    assert!(!slug.contains(':') && !slug.contains('\\') && !slug.contains('/'));
    let tp = resolve_claude_transcript_path("abc-123", &tmp.path, Some(&tmp.path)).unwrap();
    assert!(tp.ends_with("abc-123.jsonl"));
}

#[tokio::test]
async fn selfcheck_degradation_is_explicit_and_rejects_rewind_with_reason() {
    // Case A: Spawn / node binary failure -> explicit degraded report, never silent.
    let runner_fail = Arc::new(MockClaudeBridgeRunner::failing("node executable missing"));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge_fail = ClaudeBridge::with_runner(cfg.clone(), runner_fail);
    let rep_fail = bridge_fail.startup_self_check().await;
    assert!(!rep_fail.available);
    assert!(!rep_fail.rewind_available);
    assert!(!rep_fail.can_tail_strip_thinking);
    assert!(rep_fail.error.as_deref().unwrap_or("").contains("node executable missing"));
    assert!(rep_fail.warnings.iter().any(|w| w.code == "CLAUDE_BRIDGE_STARTUP_DEGRADED"));

    // Case B: CLI available without --resume-session-at -> rewind_available=false, emits warning, RewindTo returns CapabilityUnsupported.
    let runner_no_rewind = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => {
                emit(json!({
                    "type": "response",
                    "id": id,
                    "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "cli",
                        "capabilities": {
                            "rewind_available": false,
                            "can_tail_strip_thinking": true
                        },
                        "selfcheck": {
                            "sdk": { "available": false, "resume_session_at_supported": false, "error": "SDK missing" },
                            "cli": { "available": true, "version": "2.1.0", "resume_session_at_supported": false, "error": "unknown option --resume-session-at" },
                            "rewind_available": false,
                            "preferred_transport": "cli",
                            "can_tail_strip_thinking": true,
                            "warnings": [{
                                "code": "REWIND_UNAVAILABLE_DEGRADED",
                                "message": "Degraded to window-handoff compaction only"
                            }]
                        }
                    }
                }));
            }
            "send_turn" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }));
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-deg", "uuid": "u-deg-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-deg", "safe_rewind_anchor": "u-deg-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 5, "cache_read": 0, "cache_write": 100, "output": 2 } }
                }}));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }));
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let bridge_deg = ClaudeBridge::with_runner(cfg, runner_no_rewind);
    let opened = bridge_deg.open(OpenSession {
        session_id: SessionId::new("s-deg"),
        provider_id: ProviderId::new("claude-bridge"),
        model_id: "haiku".to_owned(),
        thinking: ThinkingLevel::Medium,
        workspace_root: std::env::temp_dir().to_string_lossy().into_owned(),
        system_layers: vec!["sys".to_owned()],
        tools_schema: json!([]),
        resume_checkpoint_ref: None,
    }).await.expect("open degraded bridge succeeds with rewind_available=false");
    assert_eq!(opened.capabilities.squash_strategy, SquashStrategy::ResumeSessionAt);
    assert!(!opened.capabilities.rewind_available);
    assert!(!bridge_deg.capabilities().rewind_available);

    let mut stream = bridge_deg.run_turn(
        "s-deg", "r-1", "haiku",
        std::env::temp_dir().to_string_lossy().into_owned(),
        vec!["sys".to_owned()], "hi", None, ThinkingLevel::Low, CancellationToken::new(),
    ).await.expect("turn succeeds in degraded mode");
    let mut warnings = Vec::new();
    while let Some(item) = next_item(&mut stream).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            warnings.push(message);
        }
    }
    assert!(warnings.iter().any(|w| w.contains("REWIND_UNAVAILABLE_DEGRADED")));

    let rewind_err = bridge_deg.command(BackendCommand::RewindTo {
        checkpoint_id: CheckpointId::new("cp-1"),
        backend_checkpoint_ref: Some("u-deg-1".to_owned()),
        system_squash: "summary".to_owned(),
    }).await.expect_err("rewind must explicitly fail when degraded");
    assert!(matches!(rewind_err, ProviderError::CapabilityUnsupported { .. }));
}

#[tokio::test]
async fn cross_turn_continuation_rewind_to_and_idle_tail_strip_with_cache_degradation() {
    let tmp = TempDir::new("mock_flow");
    let claude_cfg = tmp.path.join("claude_cfg");
    let ws_dir = tmp.path.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let slug = compute_claude_project_slug(&ws_dir);
    let proj_dir = claude_cfg.join("projects").join(slug);
    std::fs::create_dir_all(&proj_dir).unwrap();
    let transcript_file = proj_dir.join("cs-live-1.jsonl");
    std::fs::write(&transcript_file, "{}\n").unwrap();

    let turn_no = Arc::new(AtomicUsize::new(0));
    let turn_no_cb = Arc::clone(&turn_no);
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
        let id = req["id"].clone();
        let op = req["op"].as_str().unwrap_or("");
        match op {
            "initialize" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "sdk",
                        "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                        "selfcheck": {
                            "sdk": { "available": true, "resume_session_at_supported": true },
                            "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                            "rewind_available": true,
                            "preferred_transport": "sdk",
                            "can_tail_strip_thinking": true,
                            "warnings": []
                        }
                    }
                }));
            }
            "send_turn" | "rewind" => {
                let n = turn_no_cb.fetch_add(1, Ordering::SeqCst) + 1;
                let anchor = format!("uuid-turn-{n}");
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": format!("t-{n}") } }));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }));
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-live-1", "uuid": anchor,
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("reply-{n}") }] }
                }}));
                // Turn 3 simulates cache miss degradation after tail strip.
                let cache_check = if n == 3 {
                    json!({ "degrade": true, "reason": "cache_read dropped to 0 after strip" })
                } else {
                    Value::Null
                };
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-live-1", "safe_rewind_anchor": anchor, "is_error": false,
                    "cache_check": cache_check,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 9000, "cache_write": 600, "output": 5 } }
                }}));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }));
            }
            "strip_tail" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": { "changed": true, "strippedBlocks": 1, "droppedEntries": 1 }
                }));
            }
            "steer" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "steered": true } }));
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    cfg.claude_config_dir = Some(claude_cfg);
    let bridge = ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // Turn 1
    let mut s1 = bridge.run_turn(
        "sess-1", "run-1", "haiku",
        ws_dir.to_string_lossy().into_owned(),
        vec!["sys".to_owned()], "remember ORANGE", None, ThinkingLevel::Medium, CancellationToken::new(),
    ).await.unwrap();
    let mut events1 = Vec::new();
    while let Some(item) = next_item(&mut s1).await {
        events1.push(item.unwrap());
    }
    assert_eq!(bridge.claude_session_id("sess-1").as_deref(), Some("cs-live-1"));
    assert_eq!(bridge.session_safe_rewind_anchor("sess-1").as_deref(), Some("uuid-turn-1"));

    // Turn 2: cross-turn continuation must send session_id="cs-live-1"
    let mut s2 = bridge.run_turn(
        "sess-1", "run-2", "haiku",
        ws_dir.to_string_lossy().into_owned(),
        vec!["sys".to_owned()], "remember NOISE", None, ThinkingLevel::Medium, CancellationToken::new(),
    ).await.unwrap();
    while let Some(item) = next_item(&mut s2).await {
        item.unwrap();
    }

    // Unsafe rewind UUID must be rejected
    let bad_rw = bridge.prepare_rewind("sess-1", Some("nonexistent-uuid"), "squash");
    assert!(bad_rw.is_err());

    // Schedule valid RewindTo Turn 1 anchor via BackendControl
    let ack = bridge.command(BackendCommand::RewindTo {
        checkpoint_id: CheckpointId::new("cp-1"),
        backend_checkpoint_ref: Some("uuid-turn-1".to_owned()),
        system_squash: "Turn1 summary".to_owned(),
    }).await.unwrap();
    assert!(ack.accepted);
    assert_eq!(ack.ack_ref.as_deref(), Some("uuid-turn-1"));

    // Turn 3: executes rewind + triggers cache-miss tail-strip degradation
    let mut s3 = bridge.run_turn_with_options(
        "sess-1", "run-3", "haiku",
        ws_dir.to_string_lossy().into_owned(),
        vec!["sys".to_owned()], "what is codeword?", ClaudeTurnOptions::with_thinking(ThinkingLevel::Low),
        CancellationToken::new(),
    ).await.unwrap();
    let mut saw_cache_warn = false;
    while let Some(item) = next_item(&mut s3).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            if message.contains("TAIL_STRIP_CACHE_MISS_DEGRADED") {
                saw_cache_warn = true;
            }
        }
    }
    assert!(saw_cache_warn, "must emit warning when post-strip cache misses");
    assert!(!bridge.capabilities().can_tail_strip_thinking, "tail strip must degrade to false after cache miss");

    let rpcs = runner.recorded_rpcs.lock().unwrap().clone();
    let send_t2 = rpcs.iter().filter(|r| r["op"] == "send_turn").nth(1).unwrap();
    assert_eq!(send_t2["params"]["session_id"], "cs-live-1");

    let rewind_rpc = rpcs.iter().find(|r| r["op"] == "rewind").expect("rewind rpc");
    assert_eq!(rewind_rpc["params"]["resume_session_at"], "uuid-turn-1");
    assert_eq!(rewind_rpc["params"]["session_id"], "cs-live-1");
    assert!(rewind_rpc["params"]["prompt"].as_str().unwrap().contains("[Rewind-Squash Summary]"));

    let strip_calls = rpcs.iter().filter(|r| r["op"] == "strip_tail").count();
    assert!(strip_calls >= 2, "expected Idle-boundary strip_tail calls, got {strip_calls}");

    bridge.close_session("sess-1");
}

#[tokio::test]
async fn real_node_bridge_offline_strip_tail_rewrites_transcript_in_idle_state() {
    // Exercises the real W13a Node bridge (`bridge/claude/main.mjs`) offline for strip_tail + selfcheck.
    let tmp = TempDir::new("real_node_strip");
    let transcript = tmp.path.join("sess-offline.jsonl");
    let original = [
        json!({"type":"user","uuid":"u1","parentUuid":null,"message":{"role":"user","content":"hello"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret thought","signature":"sig1"}]}}),
        json!({"type":"assistant","uuid":"a2","parentUuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"final"}]}}),
    ].iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    std::fs::write(&transcript, &original).unwrap();

    let bridge = ClaudeBridge::new(ClaudeBridgeConfig::default());
    let sc = bridge.startup_self_check().await;
    // Node + bridge/claude/main.mjs should run cleanly on this host.
    assert!(sc.can_tail_strip_thinking, "selfcheck tail strip should pass: {sc:?}");

    assert!(sc.available, "node bridge should be available: {sc:?}");
    assert_eq!(sc.preferred_transport, "sdk");
    assert!(sc.rewind_available);

    // Directly exercise the real Node process (bridge/claude/main.mjs):
    // initialize -> strip_tail (Idle) -> shutdown, and verify thinking block is removed + backup created.
    let node_bin = resolve_node_bin(None);
    let script = default_claude_bridge_script().expect("default_claude_bridge_script");
    let mut spawned = SystemClaudeBridgeRunner
        .spawn(&node_bin, &script, &tmp.path, &[])
        .expect("spawn real node claude bridge");
    let mut stdout_reader = BufReader::new(spawned.stdout);

    let send_rpc = |stdin: &mut Box<dyn Write + Send>, reader: &mut BufReader<Box<dyn Read + Send>>, req: Value| -> Value {
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
        let req_id = req["id"].clone();
        loop {
            let mut resp_line = String::new();
            let n = reader.read_line(&mut resp_line).unwrap();
            assert!(n > 0, "unexpected EOF waiting for RPC response to {req}");
            let val: Value = serde_json::from_str(resp_line.trim()).unwrap();
            if val.get("id") == Some(&req_id) {
                return val;
            }
        }
    };

    let init_resp = send_rpc(
        &mut spawned.stdin,
        &mut stdout_reader,
        json!({"id": 1, "op": "initialize", "params": {"cwd": tmp.path.to_string_lossy(), "session_id": "sess-offline", "enable_thinking_tail_strip": true}}),
    );
    assert_eq!(init_resp["ok"], true, "initialize ok: {init_resp}");

    let strip_resp = send_rpc(
        &mut spawned.stdin,
        &mut stdout_reader,
        json!({"id": 2, "op": "strip_tail", "params": {"transcript_path": transcript.to_string_lossy()}}),
    );
    assert_eq!(strip_resp["ok"], true, "strip_tail ok: {strip_resp}");
    assert_eq!(strip_resp["result"]["changed"], true);

    let shut_resp = send_rpc(
        &mut spawned.stdin,
        &mut stdout_reader,
        json!({"id": 3, "op": "shutdown", "params": {}}),
    );
    assert_eq!(shut_resp["ok"], true, "shutdown ok: {shut_resp}");
    drop(spawned.stdin);
    (spawned.kill)();

    let content_after = std::fs::read_to_string(&transcript).unwrap();
    assert!(!content_after.contains("secret thought"), "thinking should be stripped: {content_after}");
    assert!(content_after.contains("final"), "final text must remain: {content_after}");
}

#[test]
fn parser_ignores_junk_and_eof_without_result_is_explicit() {
    let mut p = ClaudeStreamParser::new();
    for junk in [
        "",
        "   ",
        "not json at all",
        "[]",
        "42",
        "\"a string\"",
        r#"{"type":"event","event":"unknown_event"}"#,
    ] {
        assert!(p.feed_line(junk).is_empty(), "junk line must not emit: {junk:?}");
    }

    let partial = p.feed_line(
        r#"{"type":"assistant","session_id":"cs-eof","uuid":"u-eof","message":{"role":"assistant","content":[{"type":"text","text":"partial"}]}}"#,
    );
    assert!(partial
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "partial")));
    assert!(!partial.iter().any(|e| e.is_err()), "partial assistant message must not error: {partial:?}");
    assert!(!p.has_finished());

    let eof = p.finish_on_eof(None);
    assert!(matches!(
        eof.as_slice(),
        [Err(ProviderError::Transport { retryable: true, message })] if message.contains("ended unexpectedly")
    ));

    // A completed result finalizes quietly instead.
    let mut done = ClaudeStreamParser::new();
    let evs = done.feed_line(
        r#"{"type":"result","is_error":false,"result":"done","usage":{"input":1,"output":2}}"#,
    );
    assert!(evs
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "done")));
    assert!(evs
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(done.has_finished());
    assert!(done.finish_on_eof(None).is_empty());
}

#[test]
fn transcript_path_rejects_unsafe_session_ids() {
    let tmp = TempDir::new("txpath");
    for bad in [
        "",
        "   ",
        "../escape",
        "a/b",
        "a\\b",
        "id with space",
        "id?x",
        "id:stream",
    ] {
        assert!(
            resolve_claude_transcript_path(bad, &tmp.path, Some(&tmp.path)).is_none(),
            "unsafe session id must be rejected: {bad:?}"
        );
    }
    let ok = resolve_claude_transcript_path(
        "3f51934c-30cf-4a74-bff0-5a820b22a3b7",
        &tmp.path,
        Some(&tmp.path),
    )
    .expect("valid session id resolves");
    assert!(ok.starts_with(tmp.path.join("projects")));
    assert_eq!(
        ok.file_name().and_then(|n| n.to_str()),
        Some("3f51934c-30cf-4a74-bff0-5a820b22a3b7.jsonl")
    );
    // Even a not-yet-existing workspace yields a separator-free project slug.
    let missing = tmp.path.join("missing-ws");
    let slug = compute_claude_project_slug(&missing);
    assert!(!slug.contains('/') && !slug.contains('\\') && !slug.contains(':'));
}

#[tokio::test]
async fn tail_strip_and_rewind_refusals_are_explicit() {
    let mut disabled = ClaudeBridgeConfig::default();
    disabled.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    disabled.enable_thinking_tail_strip = false;
    let bridge_disabled = ClaudeBridge::new(disabled);
    assert!(!bridge_disabled.capabilities().can_tail_strip_thinking);
    let err = bridge_disabled
        .strip_tail("sess-any", None, false)
        .await
        .expect_err("disabled tail strip must fail explicitly");
    assert!(matches!(err, ProviderError::CapabilityUnsupported { .. }), "{err:?}");

    let mut enabled = ClaudeBridgeConfig::default();
    enabled.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge = ClaudeBridge::new(enabled);
    let err = bridge
        .strip_tail("sess-missing", None, false)
        .await
        .expect_err("unknown session must fail explicitly");
    assert!(matches!(err, ProviderError::Protocol { .. }), "{err:?}");
    let err = bridge
        .prepare_rewind("sess-missing", None, "")
        .expect_err("unknown session rewind must fail explicitly");
    assert!(matches!(err, ProviderError::Protocol { .. }), "{err:?}");
}

#[tokio::test]
async fn no_transport_selfcheck_degrades_explicitly_and_blocks_turns() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        if req["op"].as_str() == Some("initialize") {
            emit(json!({
                "type": "response",
                "id": req["id"].clone(),
                "ok": true,
                "result": {
                    "state": "Idle",
                    "preferred_transport": "none",
                    "capabilities": {},
                    "selfcheck": {
                        "sdk": { "available": false, "resume_session_at_supported": false, "error": "sdk not installed" },
                        "cli": { "available": false, "resume_session_at_supported": false, "error": "claude cli missing" },
                        "rewind_available": false,
                        "preferred_transport": "none",
                        "can_tail_strip_thinking": false,
                        "warnings": []
                    }
                }
            }));
        }
    })));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    let rep = bridge.startup_self_check().await;
    assert!(!rep.available);
    assert!(!rep.rewind_available);
    assert!(!rep.can_tail_strip_thinking);
    let err_msg = rep.error.clone().unwrap_or_default();
    assert!(err_msg.contains("No Claude transport available"), "{err_msg}");
    assert!(
        err_msg.contains("sdk not installed") && err_msg.contains("claude cli missing"),
        "{err_msg}"
    );
    assert!(rep.warnings.iter().any(|w| w.code == "NO_TRANSPORT_AVAILABLE"));

    let turn = bridge
        .run_turn(
            "sess-none",
            "run-none",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await;
    match turn {
        Err(ProviderError::CapabilityUnsupported { .. }) => {}
        Err(other) => panic!("expected CapabilityUnsupported, got {other:?}"),
        Ok(_) => panic!("turn must fail explicitly when no transport is available"),
    }
}

#[tokio::test]
async fn idle_without_result_is_an_explicit_error() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => emit(json!({
                "type": "response", "id": id, "ok": true,
                "result": {
                    "state": "Idle", "preferred_transport": "sdk",
                    "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                    "selfcheck": {
                        "sdk": { "available": true, "resume_session_at_supported": true },
                        "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                        "rewind_available": true, "preferred_transport": "sdk",
                        "can_tail_strip_thinking": true, "warnings": []
                    }
                }
            })),
            "send_turn" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t-x" } }));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }));
                // No turn_completed/result at all: the bridge jumps straight back to Idle.
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }));
            }
            "shutdown" => emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } })),
            _ => {}
        }
    })));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    let mut stream = bridge
        .run_turn(
            "sess-silent",
            "run-silent",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .expect("turn accepted");
    let mut items = Vec::new();
    while let Some(item) = next_item(&mut stream).await {
        items.push(item);
    }
    assert!(
        items.iter().any(|i| matches!(
            i,
            Err(ProviderError::Transport { retryable: true, message })
                if message.contains("Idle without a result")
        )),
        "expected explicit idle-without-result error, got {items:?}"
    );
}

// ── W14 r1 回归：重启后按持久化 claude_session_id 续接 ──

#[tokio::test]
async fn restored_claude_session_id_is_used_on_first_turn_after_restart() {
    let tmp = TempDir::new("restore_csid");
    let ws_dir = tmp.path.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();

    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "cli",
                        "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                        "selfcheck": {
                            "sdk": { "available": true, "resume_session_at_supported": true },
                            "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                            "rewind_available": true,
                            "preferred_transport": "cli",
                            "can_tail_strip_thinking": true,
                            "warnings": []
                        }
                    }
                }));
            }
            "send_turn" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }));
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-restored-1", "uuid": "u-restored-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "resumed" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-restored-1", "safe_rewind_anchor": "u-restored-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 0, "cache_write": 0, "output": 1 } }
                }}));
                emit(json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }));
            }
            "strip_tail" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": { "changed": false, "strippedBlocks": 0, "droppedEntries": 0 }
                }));
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge =
        ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // 模拟进程重启：全新 bridge（内存无会话），只靠持久化读回的 claude_session_id 续接。
    assert_eq!(bridge.claude_session_id("sess-restart"), None);
    let mut opts = ClaudeTurnOptions::with_thinking(ThinkingLevel::Medium);
    opts.restore_session_id = Some("cs-restored-1".to_owned());
    let mut stream = bridge
        .run_turn_with_options(
            "sess-restart",
            "run-1",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "follow up",
            opts,
            CancellationToken::new(),
        )
        .await
        .expect("turn after restart");
    while next_item(&mut stream).await.is_some() {}

    let inits: Vec<Value> = runner
        .recorded_rpcs
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["op"] == "initialize")
        .cloned()
        .collect();
    assert_eq!(inits.len(), 1, "one process init expected");
    assert_eq!(
        inits[0]["params"]["session_id"], "cs-restored-1",
        "restored claude_session_id must be passed to bridge initialize"
    );
    assert_eq!(
        bridge.claude_session_id("sess-restart").as_deref(),
        Some("cs-restored-1")
    );
}
