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
    compute_claude_project_slug, default_claude_bridge_script, normalize_claude_model, resolve_claude_transcript_path,
    resolve_node_bin, restore_mcp_tool_name, thinking_level_to_bridge_params, ClaudeBridge, ClaudeBridgeConfig,
    ClaudeBridgeRunner, ClaudeContextHandoff, ClaudeMcpSessionEnv, ClaudeRunningBatch, ClaudeStreamParser,
    ClaudeTurnOptions, SpawnedClaudeBridge, SystemClaudeBridgeRunner,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError, SquashStrategy, ThinkingLevel};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[test]
fn selfcheck_false_without_upstream_warnings_still_explains_degradation() {
    let report = harness_providers::claude_bridge::self_check_from_init(
        &json!({"selfcheck":{"sdk":{"available":true,"resume_session_at_supported":false},"cli":{"available":false},"preferred_transport":"sdk","rewind_available":false,"can_tail_strip_thinking":false,"warnings":[]}}),
        true,
    );
    assert!(report.available);
    assert!(!report.rewind_available);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.code == "REWIND_UNAVAILABLE_DEGRADED" && w.message.contains("仍可正常对话")));
    assert!(report.warnings.iter().any(|w| w.code == "TAIL_STRIP_UNAVAILABLE_DEGRADED"));
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("harness_claude_test_{prefix}_{}_{}", std::process::id(), id));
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
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/claude/fixtures").join(rel)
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
    spawn_env: Mutex<Vec<Vec<(String, String)>>>,
    handler: HandlerFn,
    fail_spawn: Option<String>,
    killed: Arc<AtomicBool>,
    stdout_control: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
}

impl MockClaudeBridgeRunner {
    fn new(handler: HandlerFn) -> Self {
        Self {
            recorded_rpcs: Arc::new(Mutex::new(Vec::new())),
            spawn_env: Mutex::new(Vec::new()),
            handler,
            fail_spawn: None,
            killed: Arc::new(AtomicBool::new(false)),
            stdout_control: Mutex::new(None),
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            recorded_rpcs: Arc::new(Mutex::new(Vec::new())),
            spawn_env: Mutex::new(Vec::new()),
            handler: Arc::new(|_, _| {}),
            fail_spawn: Some(msg.to_owned()),
            killed: Arc::new(AtomicBool::new(false)),
            stdout_control: Mutex::new(None),
        }
    }
}

impl ClaudeBridgeRunner for MockClaudeBridgeRunner {
    fn spawn(
        &self,
        _node_bin: &Path,
        _script_path: &Path,
        _cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.spawn_env.lock().unwrap().push(env_vars.to_vec());
        if let Some(ref err) = self.fail_spawn {
            return Err(ProviderError::Transport { message: err.clone(), retryable: false });
        }
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        *self.stdout_control.lock().unwrap() = Some(out_tx.clone());
        let recorded = Arc::clone(&self.recorded_rpcs);
        let handler = Arc::clone(&self.handler);
        let killed = Arc::clone(&self.killed);

        let out_tx_clone = out_tx.clone();
        let emit = move |v: Value| {
            if v.is_null() {
                let _ = out_tx_clone.send(Vec::new());
                return;
            }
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
            stdout: Box::new(ChannelReader { rx: out_rx, cur: Vec::new(), pos: 0 }),
            kill: Arc::new(move || {
                kill_flag.store(true, Ordering::Release);
                let _ = out_tx_kill.send(Vec::new());
            }),
        })
    }
}

#[tokio::test]
async fn switching_claude_sdk_labels_changes_selfcheck_spawn_env() {
    use harness_providers::ClaudeChannel;
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        emit(json!({"type":"response","id":req["id"],"ok":true,"result": {
            "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
        }}));
    })));
    let bridge = ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            extra_env: vec![("CLAUDE_CODE_ENTRYPOINT".into(), "existing".into())],
            ..Default::default()
        },
        runner.clone(),
    );
    assert_eq!(bridge.channel(), ClaudeChannel::Sdk);
    assert!(bridge.startup_self_check().await.available);
    bridge.set_channel(ClaudeChannel::SdkHarness);
    assert!(bridge.cached_self_check().is_none());
    assert!(bridge.startup_self_check().await.available);
    bridge.set_channel(ClaudeChannel::Sdk);
    assert!(bridge.startup_self_check().await.available);
    let envs = runner.spawn_env.lock().unwrap();
    let value = |i: usize, key: &str| envs[i].iter().find(|(k, _)| k == key).unwrap().1.as_str();
    assert_eq!((value(0, "HARNESS_CLAUDE_CHANNEL"), value(0, "CLAUDE_CODE_ENTRYPOINT")), ("sdk", "existing"));
    assert_eq!((value(1, "HARNESS_CLAUDE_CHANNEL"), value(1, "CLAUDE_CODE_ENTRYPOINT")), ("sdk_harness", "harness"));
    assert_eq!(value(2, "CLAUDE_CODE_ENTRYPOINT"), "existing");
}

#[tokio::test]
async fn a_self_check_that_ends_after_a_channel_switch_says_nothing_about_the_new_channel() {
    use harness_providers::ClaudeChannel;
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let runner = MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            wait.lock().unwrap().recv().unwrap();
        }
        regression_init(req, emit);
    }));
    let config = ClaudeBridgeConfig { init_timeout: std::time::Duration::from_secs(30), ..regression_config() };
    let bridge = ClaudeBridge::with_runner(config, Arc::new(runner));
    let check = bridge.startup_self_check();
    bridge.set_channel(ClaudeChannel::InteractiveCli);
    release.send(()).unwrap();
    assert!(check.await.rewind_available);
    assert!(bridge.cached_self_check().is_none());
    assert!(!bridge.capabilities().rewind_available);

    bridge.set_channel(ClaudeChannel::default());
    release.send(()).unwrap();
    bridge.startup_self_check().await;
    assert!(bridge.cached_self_check().is_some_and(|report| report.rewind_available));
    assert!(bridge.capabilities().rewind_available);
}

#[tokio::test]
async fn interactive_channel_does_not_resume_an_sdk_native_reference() {
    use harness_providers::ClaudeChannel;
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        let id = &req["id"];
        match req["op"].as_str() {
            Some("initialize") => emit(json!({"type":"response","id":id,"ok":true,"result":{
                "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
            }})),
            Some("send_turn") => {
                emit(json!({"type":"response","id":id,"ok":true,"result":{"accepted":true}}));
                emit(
                    json!({"type":"event","event":"turn_completed","data":{"session_id":"old-sdk-reference","is_error":false}}),
                );
                emit(json!({"type":"event","event":"state_changed","data":{"from":"Draining","to":"Idle"}}));
            }
            _ => emit(json!({"type":"response","id":id,"ok":true,"result":{}})),
        }
    })));
    let bridge = ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        },
        runner.clone(),
    );
    let mut first = bridge
        .run_turn(
            "session",
            "first",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(frame) = std::future::poll_fn(|cx| first.as_mut().poll_next(cx)).await {
        assert!(frame.is_ok(), "unexpected fake stream error: {frame:?}");
    }
    assert_eq!(bridge.claude_session_id("session").as_deref(), Some("old-sdk-reference"));
    bridge.set_channel(ClaudeChannel::InteractiveCli);
    let second = bridge
        .run_turn(
            "session",
            "second",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(second, Err(ProviderError::CapabilityUnsupported{capability}) if capability.contains("另一 Claude 配置目录"))
    );
    assert_eq!(runner.spawn_env.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn usage_refresh_runs_in_background_and_is_single_flight() {
    // The bridge never answers the usage request: nobody may wait for it, and repeated calls send one request.
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        let id = &req["id"];
        match req["op"].as_str() {
            Some("initialize") => emit(json!({"type":"response","id":id,"ok":true,"result":{
                "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
            }})),
            Some("send_turn") => {
                emit(json!({"type":"response","id":id,"ok":true,"result":{"accepted":true}}));
                emit(json!({"type":"event","event":"quota","data":{"stale":false,"observed_at_ms":100,"windows":[
                    {"id":"five_hour","used_percent":35.0,"reset_at_ms":200,"observed_at_ms":100,"source":"claude:usage"}]}}));
                emit(json!({"type":"event","event":"turn_completed","data":{"session_id":"native","is_error":false}}));
                emit(json!({"type":"event","event":"state_changed","data":{"from":"Draining","to":"Idle"}}));
            }
            Some("usage") => {}
            _ => emit(json!({"type":"response","id":id,"ok":true,"result":{}})),
        }
    })));
    let bridge = Arc::new(ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        },
        runner.clone(),
    ));
    let mut turn = bridge
        .run_turn(
            "session",
            "first",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(frame) = std::future::poll_fn(|cx| turn.as_mut().poll_next(cx)).await {
        assert!(frame.is_ok(), "unexpected fake stream error: {frame:?}");
    }
    drop(turn);
    let usage_calls = || runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "usage").count();
    assert_eq!(bridge.cached_usage()["windows"][0]["used_percent"], 35.0);

    let started = std::time::Instant::now();
    bridge.request_usage_refresh();
    bridge.request_usage_refresh();
    // The cache is readable at once, not after the 2s bridge timeout.
    assert_eq!(bridge.cached_usage()["stale"], false);
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "{:?}", started.elapsed());
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while usage_calls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background refresh reaches the bridge");
    bridge.request_usage_refresh();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(usage_calls(), 1, "an in-flight refresh must absorb later requests");

    // After the timeout the reading is kept but stale, and the next kick asks again.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while bridge.cached_usage()["stale"] != true {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed-out refresh marks the cache stale");
    assert_eq!(bridge.cached_usage()["windows"][0]["used_percent"], 35.0);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            bridge.request_usage_refresh();
            if usage_calls() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a finished refresh releases the single-flight slot");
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
    let u1 = evs1
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage in 07-rw-t1");
    assert_eq!(u1.input_tokens, 2);
    assert_eq!(u1.output_tokens, 4);
    assert_eq!(u1.cache_write_tokens, 7830);
    assert!(u1.cache_write_known);
    assert_eq!(u1.cache_write_1h_tokens, Some(7830));
    assert_eq!(u1.quota_bucket_id.as_ref().map(|q| q.as_str()), Some("claude:weekly"));
    assert!(evs1.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop")
    ));

    // 2. Tool use/result boundary fixture (12-tt-t1-tool.jsonl)
    // Ensure open tool_use UUID (cd29dc0a-...) is NOT captured as safe_rewind_anchor!
    let tt1 = read_fixture("sanitized/12-tt-t1-tool.jsonl");
    let mut p2 = ClaudeStreamParser::new();
    let mut evs2 = Vec::new();
    for line in tt1.lines() {
        evs2.extend(p2.feed_line(line));
    }
    assert!(
        !evs2.iter().any(|e| matches!(
            e,
            Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref })
            if backend_checkpoint_ref == "cd29dc0a-56cc-406c-82e8-bb2158e2443b"
        )),
        "unclosed tool_use assistant UUID must NEVER become a safe rewind anchor"
    );
    assert_eq!(p2.safe_rewind_anchor(), Some("794f9bef-3486-4eed-be38-fc153b679671"));
    assert!(evs2.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ToolCall { .. })))));
    assert!(evs2.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")
    ));

    // 3. Thinking fixture (01-think-t1.jsonl)
    let th1 = read_fixture("sanitized/01-think-t1.jsonl");
    let mut p3 = ClaudeStreamParser::new();
    let mut evs3 = Vec::new();
    for line in th1.lines() {
        evs3.extend(p3.feed_line(line));
    }
    assert!(evs3.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")
    ));
    assert_eq!(p3.safe_rewind_anchor(), Some("b28931f9-ead2-4b96-8d12-f3484aa99100"));
}

#[test]
fn helpers_slug_model_and_thinking_mapping_are_consistent() {
    assert_eq!(normalize_claude_model("claude/haiku"), "claude-haiku-5-5");
    assert_eq!(normalize_claude_model("claude/fable"), "claude-fable-5-2");
    assert_eq!(normalize_claude_model("claude-haiku-5-5"), "claude-haiku-5-5");
    assert_eq!(restore_mcp_tool_name("mcp__harness__write"), "write");
    assert_eq!(restore_mcp_tool_name("other_tool"), "other_tool");
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::XHigh), (Some("high"), Some(8192)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::XHigh), (Some("xhigh"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("fable", ThinkingLevel::Max), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("claude-opus-4-6", ThinkingLevel::XHigh), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::Max), (Some("high"), Some(8192)));
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::Off), (None, Some(0)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::Off), (Some("low"), Some(1024)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::Persistent), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("some-haiku", ThinkingLevel::Max), (Some("high"), Some(8192)));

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

    // Case B: CLI available without --resume-session-at -> rewind_available=false, emits warning, RewindTo returns
    // CapabilityUnsupported.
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
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-deg", "uuid": "u-deg-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-deg", "safe_rewind_anchor": "u-deg-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 5, "cache_read": 0, "cache_write": 100, "output": 2 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let bridge_deg = ClaudeBridge::with_runner(cfg, runner_no_rewind);
    let report = bridge_deg.startup_self_check().await;
    assert!(report.available, "a bridge without rewind still answers");
    assert_eq!(report.capabilities.squash_strategy, SquashStrategy::ResumeSessionAt);
    assert!(!report.capabilities.rewind_available);
    assert!(!bridge_deg.capabilities().rewind_available);

    let mut stream = bridge_deg
        .run_turn(
            "s-deg",
            "r-1",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .expect("turn succeeds in degraded mode");
    let mut warnings = Vec::new();
    while let Some(item) = next_item(&mut stream).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            warnings.push(message);
        }
    }
    assert!(warnings.iter().any(|w| w.contains("REWIND_UNAVAILABLE_DEGRADED")));

    let refused = bridge_deg
        .run_turn_with_options(
            "s-deg",
            "r-2",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "again",
            rewind_to("u-deg-1", "summary"),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(refused, Err(ProviderError::CapabilityUnsupported { .. })), "a rewind must fail with its reason");
}

/// A turn that starts again after the answer `anchor` and carries the summary of what came later.
fn rewind_to(anchor: &str, summary: &str) -> ClaudeTurnOptions {
    let mut options = ClaudeTurnOptions::with_thinking(ThinkingLevel::Low);
    options.resume_session_at = Some(anchor.to_owned());
    options.system_squash = Some(summary.to_owned());
    options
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
    write_rewind_transcript(&transcript_file, "cs-live-1", "uuid-turn-1");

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
                let csid = if req["params"]["prompt"] == "other session" { "cs-live-2" } else { "cs-live-1" };
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": format!("t-{n}") } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": csid, "uuid": anchor,
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("reply-{n}") }] }
                }}));
                // Turn 3 simulates a partial cache miss. Turn 4 belongs to a different session.
                let cache_check = if n == 3 {
                    json!({ "degrade": true, "reason": "partial cache_read dropped below threshold" })
                } else {
                    Value::Null
                };
                let guard = match n {
                    3 => json!({ "strikes": 1, "cooldown_turns_remaining": 3 }),
                    5..=6 => json!({ "strikes": 1, "cooldown_turns_remaining": 7 - n }),
                    _ => Value::Null,
                };
                if n == 7 {
                    // A new parser handles this turn. The warning alone must clear the session marker.
                    emit(json!({ "type": "event", "event": "warning", "data": {
                        "code": "TAIL_STRIP_RESTORED", "message": "cooldown elapsed"
                    }}));
                }
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": csid, "safe_rewind_anchor": anchor, "is_error": false,
                    "cache_check": cache_check, "tail_strip_guard": guard,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 9000, "cache_write": 600, "output": 5 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "strip_tail" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": { "changed": true, "strippedBlocks": 1, "droppedEntries": 1 }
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
    cfg.claude_config_dir = Some(claude_cfg);
    let bridge = ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // Turn 1
    let mut s1 = bridge
        .run_turn(
            "sess-1",
            "run-1",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "remember ORANGE",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut events1 = Vec::new();
    while let Some(item) = next_item(&mut s1).await {
        events1.push(item.unwrap());
    }
    assert_eq!(bridge.claude_session_id("sess-1").as_deref(), Some("cs-live-1"));
    assert_eq!(bridge.session_safe_rewind_anchor("sess-1").as_deref(), Some("uuid-turn-1"));

    // Turn 2: cross-turn continuation must send session_id="cs-live-1"
    let mut s2 = bridge
        .run_turn(
            "sess-1",
            "run-2",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "remember NOISE",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(item) = next_item(&mut s2).await {
        item.unwrap();
    }

    // Only an answer that is in the transcript is a place to go back to.
    assert!(bridge.validate_transcript_rewind("cs-live-1", &ws_dir, "nonexistent-uuid").is_err());
    bridge.validate_transcript_rewind("cs-live-1", &ws_dir, "uuid-turn-1").unwrap();

    // Turn 3: executes rewind + triggers cache-miss tail-strip degradation
    let mut s3 = bridge
        .run_turn_with_options(
            "sess-1",
            "run-3",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "what is codeword?",
            rewind_to("uuid-turn-1", "Turn1 summary"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut saw_cache_warn = false;
    while let Some(item) = next_item(&mut s3).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            if message.contains("TAIL_STRIP_CACHE_MISS_DEGRADED") {
                saw_cache_warn = true;
            }
        }
    }
    assert!(saw_cache_warn, "must emit warning when post-strip cache misses");
    let degraded = bridge.session_capabilities("sess-1");
    assert!(!degraded.can_tail_strip_thinking);
    assert!(degraded.thinking_counts_in_later_input);
    let startup = bridge.capabilities();
    assert!(startup.can_tail_strip_thinking);
    assert!(!startup.thinking_counts_in_later_input);

    let other_file = proj_dir.join("cs-live-2.jsonl");
    std::fs::write(&other_file, "{}\n").unwrap();
    let mut other = bridge
        .run_turn(
            "sess-2",
            "other-run",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec![],
            "other session",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(item) = next_item(&mut other).await {
        item.unwrap();
    }
    let healthy = bridge.session_capabilities("sess-2");
    assert!(healthy.can_tail_strip_thinking);
    assert!(!healthy.thinking_counts_in_later_input);
    let strip_count = || runner.recorded_rpcs.lock().unwrap().iter().filter(|rpc| rpc["op"] == "strip_tail").count();
    let before_retry = strip_count();
    for cooldown_turn in 1..=3 {
        let mut retry = bridge
            .run_turn(
                "sess-1",
                format!("retry-{cooldown_turn}"),
                "haiku",
                ws_dir.to_string_lossy().into_owned(),
                vec![],
                "after degradation",
                None,
                ThinkingLevel::Medium,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut saw_restored = false;
        while let Some(item) = next_item(&mut retry).await {
            if let BackendEvent::Warning { message } = item.unwrap() {
                saw_restored |= message.contains("TAIL_STRIP_RESTORED");
            }
        }
        let restored = cooldown_turn == 3;
        assert_eq!(saw_restored, restored);
        let caps = bridge.session_capabilities("sess-1");
        assert_eq!(caps.can_tail_strip_thinking, restored);
        assert_eq!(caps.thinking_counts_in_later_input, !restored);
        assert_eq!(strip_count(), before_retry + usize::from(restored));
    }

    let rpcs = runner.recorded_rpcs.lock().unwrap().clone();
    let send_t2 = rpcs.iter().filter(|r| r["op"] == "send_turn").nth(1).unwrap();
    assert_eq!(send_t2["params"]["session_id"], "cs-live-1");

    let rewind_rpc = rpcs.iter().find(|r| r["op"] == "rewind").expect("rewind rpc");
    assert_eq!(rewind_rpc["params"]["resume_session_at"], "uuid-turn-1");
    assert_eq!(rewind_rpc["params"]["session_id"], "cs-live-1");
    assert!(rewind_rpc["params"]["prompt"].as_str().unwrap().contains("[Rewind-Squash Summary]"));

    let strip_calls = rpcs.iter().filter(|r| r["op"] == "strip_tail").count();
    assert_eq!(strip_calls, 4, "one after each of the first two turns, one in the other session, one after the pause");
    let snapshots: Vec<_> = rpcs.iter().filter_map(|rpc| rpc["params"].get("tail_strip_guard")).collect();
    let remaining: Vec<_> = snapshots.iter().map(|guard| guard["cooldown_turns_remaining"].as_u64().unwrap()).collect();
    assert_eq!(remaining, [3, 2, 1]);

    bridge.close_session("sess-2");

    bridge.close_session("sess-1");
}

#[tokio::test]
async fn real_node_bridge_offline_strip_tail_rewrites_transcript_in_idle_state() {
    // Exercises the real W13a Node bridge (`bridge/claude/main.mjs`) offline for strip_tail and the self-check.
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
    assert!(sc.can_tail_strip_thinking, "tail strip should pass the self-check: {sc:?}");

    assert!(sc.available, "node bridge should be available: {sc:?}");
    assert_eq!(sc.preferred_transport, "sdk", "needs the SDK of the bridge: run `npm ci` in bridge/claude; {sc:?}");
    assert!(sc.rewind_available);

    // Directly exercise the real Node process (bridge/claude/main.mjs):
    // initialize -> strip_tail (Idle) -> shutdown, and verify thinking block is removed + backup created.
    let node_bin = resolve_node_bin(None);
    let script = default_claude_bridge_script().expect("default_claude_bridge_script");
    let mut spawned =
        SystemClaudeBridgeRunner.spawn(&node_bin, &script, &tmp.path, &[]).expect("spawn real node claude bridge");
    let mut stdout_reader = BufReader::new(spawned.stdout);

    let send_rpc =
        |stdin: &mut Box<dyn Write + Send>, reader: &mut BufReader<Box<dyn Read + Send>>, req: Value| -> Value {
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

    let shut_resp = send_rpc(&mut spawned.stdin, &mut stdout_reader, json!({"id": 3, "op": "shutdown", "params": {}}));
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
    for junk in
        ["", "   ", "not json at all", "[]", "42", "\"a string\"", r#"{"type":"event","event":"unknown_event"}"#]
    {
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
    let evs = done.feed_line(r#"{"type":"result","is_error":false,"result":"done","usage":{"input":1,"output":2}}"#);
    assert!(evs.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "done")));
    assert!(evs.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(done.has_finished());
    assert!(done.finish_on_eof(None).is_empty());
}

/// Claude Code names the transcript folder in JavaScript, where an emoji counts as two characters.
#[test]
fn a_project_folder_name_counts_characters_like_node() {
    assert_eq!(compute_claude_project_slug(Path::new("/w/项目 🚀/a")), "-w-------a");
}

#[test]
fn transcript_path_rejects_unsafe_session_ids() {
    let tmp = TempDir::new("txpath");
    for bad in ["", "   ", "../escape", "a/b", "a\\b", "id with space", "id?x", "id:stream"] {
        assert!(
            resolve_claude_transcript_path(bad, &tmp.path, Some(&tmp.path)).is_none(),
            "unsafe session id must be rejected: {bad:?}"
        );
    }
    let ok = resolve_claude_transcript_path("3f51934c-30cf-4a74-bff0-5a820b22a3b7", &tmp.path, Some(&tmp.path))
        .expect("valid session id resolves");
    assert!(ok.starts_with(tmp.path.join("projects")));
    assert_eq!(ok.file_name().and_then(|n| n.to_str()), Some("3f51934c-30cf-4a74-bff0-5a820b22a3b7.jsonl"));
    // Even a not-yet-existing workspace yields a separator-free project slug.
    let missing = tmp.path.join("missing-ws");
    let slug = compute_claude_project_slug(&missing);
    assert!(!slug.contains('/') && !slug.contains('\\') && !slug.contains(':'));
}

#[test]
fn a_bridge_with_the_tail_strip_switched_off_does_not_offer_it() {
    let mut config = ClaudeBridgeConfig::default();
    config.enable_thinking_tail_strip = false;
    assert!(!ClaudeBridge::new(config).capabilities().can_tail_strip_thinking);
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
    assert!(err_msg.contains("sdk not installed") && err_msg.contains("claude cli missing"), "{err_msg}");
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
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t-x" } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                // No turn_completed/result at all: the bridge jumps straight back to Idle.
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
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

// Resume after a restart with the stored claude_session_id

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
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-restored-1", "uuid": "u-restored-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "resumed" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-restored-1", "safe_rewind_anchor": "u-restored-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 0, "cache_write": 0, "output": 1 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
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
    let bridge = ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // A restarted process: the new bridge has no session in memory and only the stored claude_session_id.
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

    let inits: Vec<Value> =
        runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").cloned().collect();
    assert_eq!(inits.len(), 1, "one process init expected");
    assert_eq!(
        inits[0]["params"]["session_id"], "cs-restored-1",
        "restored claude_session_id must be passed to bridge initialize"
    );
    assert_eq!(bridge.claude_session_id("sess-restart").as_deref(), Some("cs-restored-1"));
}

// W13b review regressions: all offline; null in the mock stream means stdout EOF.
fn regression_init(req: &Value, emit: &dyn Fn(Value)) {
    emit(json!({"type":"response", "id":req["id"], "ok":true, "result": {
        "state":"Idle", "preferred_transport":"sdk",
        "selfcheck": { "sdk":{"available":true,"resume_session_at_supported":true},
            "cli":{"available":false}, "rewind_available":true,
            "preferred_transport":"sdk", "can_tail_strip_thinking":true, "warnings":[] }
    }}));
}

fn regression_ack(req: &Value, emit: &dyn Fn(Value)) {
    emit(json!({"type":"response","id":req["id"],"ok":true,"result":{"accepted":true}}));
}

fn regression_complete(emit: &dyn Fn(Value), anchor: &str) {
    emit(json!({"type":"event","event":"stream_message","data": {
        "type":"assistant","session_id":"cs-regression","uuid":anchor,
        "message":{"content":[{"type":"text","text":"done"}]}
    }}));
    emit(json!({"type":"event","event":"turn_completed","data": {
        "session_id":"cs-regression","safe_rewind_anchor":anchor,"is_error":false
    }}));
    emit(json!({"type":"event","event":"state_changed","data":{"to":"Idle"}}));
}

fn write_rewind_transcript(path: &Path, native: &str, anchor: &str) {
    let entry = json!({"type":"assistant","sessionId":native,"uuid":anchor,
        "message":{"content":[{"type":"text","text":"fixture"}]}});
    std::fs::write(path, format!("{entry}\n")).unwrap();
}

fn regression_config() -> ClaudeBridgeConfig {
    ClaudeBridgeConfig {
        bridge_script: Some(PathBuf::from("fake_main.mjs")),
        rpc_timeout: std::time::Duration::from_millis(100),
        shutdown_timeout: std::time::Duration::from_millis(10),
        turn_timeout: std::time::Duration::from_secs(20),
        auto_strip_tail_on_idle: false,
        ..ClaudeBridgeConfig::default()
    }
}

fn regression_tool_options(slot: Arc<Mutex<Option<CancellationToken>>>) -> ClaudeTurnOptions {
    let mut options = ClaudeTurnOptions::default();
    options.mcp_env = Some(ClaudeMcpSessionEnv {
        endpoint: "http://127.0.0.1:1".to_owned(),
        token: "offline".to_owned(),
        on_turn_tool_cancel: Some(Arc::new(move |token| {
            *slot.lock().unwrap() = Some(token);
        })),
        ..Default::default()
    });
    options
}

async fn regression_drain(mut stream: harness_providers::BackendStream) -> Vec<Result<BackendEvent, ProviderError>> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        let mut items = Vec::new();
        while let Some(item) = next_item(&mut stream).await {
            items.push(item);
        }
        items
    })
    .await
    .expect("turn must terminate")
}

#[tokio::test]
async fn bridge_timeout_preserves_observed_usage_without_double_counting_a_result() {
    for has_result in [false, true] {
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                regression_init(req, emit);
            } else if req["op"] == "send_turn" {
                regression_ack(req, emit);
                for (id, model, parent) in
                    [("child", "haiku", Some("tool")), ("synthetic", "<synthetic>", None), ("m1", "haiku", None)]
                {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"stream_event","parent_tool_use_id":parent,"event":{"type":"message_start","message":{"id":id,"model":model,"usage":{"input_tokens":10,"cache_read_input_tokens":4000,"cache_creation_input_tokens":8000}}}}}),
                    );
                }
                for (id, input, output, parent) in [
                    ("m1", 10, 1, None),
                    ("m1", 10, 5, None),
                    ("m1", 10, 5, None),
                    ("m2", 20, 7, None),
                    ("child", 99, 99, Some("tool")),
                ] {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"assistant","parent_tool_use_id":parent,"message":{"id":id,"usage":{"input_tokens":input,"output_tokens":output}}}}),
                    );
                }
                if has_result {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"result","usage":{"input_tokens":40,"output_tokens":15}}}),
                    );
                }
                // No Idle: the assembled turn fails rather than silently succeeding.
            }
        })));
        let mut config = regression_config();
        config.turn_timeout = std::time::Duration::from_millis(250);
        let bridge = ClaudeBridge::with_runner(config, runner);
        let stream = bridge
            .run_turn_with_options(
                "timeout-meter",
                "run",
                "haiku",
                ".",
                vec![],
                "go",
                ClaudeTurnOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let items = regression_drain(stream).await;
        let usage = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => {
                    Some((false, usage.input_tokens, usage.output_tokens))
                }
                Ok(BackendEvent::Model(ModelEvent::PartialUsage { usage })) => {
                    Some((true, usage.input_tokens, usage.output_tokens))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // The duplicate and child emit no checkpoint; the same ID's changed counters replace its prior value.
        let mut expected = vec![(true, 10, 1), (true, 10, 5), (true, 30, 12)];
        if has_result {
            expected.push((false, 40, 15));
        }
        assert_eq!(usage, expected);
        let snapshots: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => Some(*input_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots, [10, 20]);
        let cache_requests: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                    Some((*cache_read_tokens, *cache_write_tokens))
                }
                _ => None,
            })
            .collect();
        assert_eq!(cache_requests, [(4000, 8000), (0, 0)]);
        assert!(
            matches!(items.last(), Some(Err(ProviderError::Transport { message, .. })) if message.contains("timed out"))
        );
    }
}

#[tokio::test]
async fn an_api_error_reported_by_the_cli_is_a_warning_and_not_part_of_the_answer() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        if req["op"] == "initialize" {
            regression_init(req, emit);
        } else if req["op"] == "send_turn" {
            regression_ack(req, emit);
            emit(json!({"type":"event","event":"stream_message","data":{
                "type":"assistant","uuid":"cut","parent_tool_use_id":null,"error":"server_error",
                "message":{"id":"cut","model":"<synthetic>","content":[
                    {"type":"text","text":"API Error: Connection closed mid-response."}]}
            }}));
            regression_complete(emit, "after-cut");
        }
    })));
    let bridge = ClaudeBridge::with_runner(regression_config(), runner);
    let stream = bridge
        .run_turn_with_options(
            "synthetic-error",
            "run",
            "haiku",
            ".",
            vec![],
            "go",
            ClaudeTurnOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let items = regression_drain(stream).await;
    let answer: String = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(answer, "done");
    let warnings: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::Warning { message }) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(warnings, ["[CLAUDE_API_ERROR] API Error: Connection closed mid-response."]);
    assert!(items.iter().all(Result::is_ok), "a recovered request must not fail the turn");
}

#[test]
fn window_metering_replaces_snapshots_and_preserves_rejected_candidate() {
    use harness_providers::ClaudeStreamParser;
    for rejected in [false, true] {
        let mut parser = ClaudeStreamParser::new();
        let mut feed = |event: &str, data: Value| {
            parser
                .feed_value(&json!({"type":"event","event":event,"data":data}))
                .into_iter()
                .filter_map(|item| match item.ok()? {
                    BackendEvent::Model(ModelEvent::Usage { usage }) => {
                        Some((false, usage.input_tokens, usage.cache_read_tokens, usage.output_tokens))
                    }
                    BackendEvent::Model(ModelEvent::PartialUsage { usage }) => {
                        Some((true, usage.input_tokens, usage.cache_read_tokens, usage.output_tokens))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let start = |id: &str, input, read| {
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":id,
            "usage":{"input_tokens":input,"cache_read_input_tokens":read}}}})
        };
        let delta =
            |output| json!({"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":output}}});
        assert!(feed("stream_message", start("old", 10, 20)).is_empty());
        assert_eq!(feed("stream_message", delta(6)), [(true, 10, 20, 6)]);
        assert!(feed(
            "stream_message",
            json!({"type":"assistant","message":{"id":"old","usage":{"input_tokens":10,"output_tokens":2}}})
        )
        .is_empty());
        assert_eq!(
            feed("window_usage", json!({"usage":{"input_tokens":10,"cache_read_input_tokens":20,"output_tokens":8}})),
            [(true, 10, 20, 8)]
        );
        let (extra_in, extra_read, extra_out) = if rejected { (2, 40, 1) } else { (0, 0, 0) };
        if rejected {
            assert_eq!(
                feed(
                    "window_usage",
                    json!({"rejected_candidate":true,"usage":{"input_tokens":2,"cache_read_input_tokens":40,"output_tokens":1}})
                ),
                [(true, 12, 60, 9)]
            );
        }
        assert!(feed("stream_message", start("new", 15, 30)).is_empty());
        assert_eq!(feed("stream_message", delta(7)), [(true, 25 + extra_in, 50 + extra_read, 15 + extra_out)]);
        assert_eq!(
            feed(
                "stream_message",
                json!({"type":"result","usage":{"input_tokens":25 + extra_in,"output_tokens":20 + extra_out},
            "harness_window_result_usage":{"input_tokens":15,"cache_read_input_tokens":30,"output_tokens":12}})
            ),
            [(rejected, 25 + extra_in, 50 + extra_read, 20 + extra_out)]
        );
    }
}

/// Like the keeper, which can hand a running process to another server.
struct HotRunner(MockClaudeBridgeRunner);

impl ClaudeBridgeRunner for HotRunner {
    fn supports_hot_attach(&self) -> bool {
        true
    }
    fn spawn(
        &self,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.0.spawn(node, script, cwd, env)
    }
    fn attach_session(&self, _: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.0.spawn(Path::new(""), Path::new(""), Path::new(""), &[])
    }
}

fn assistant_text(uuid: &str) -> Value {
    json!({"type":"event","event":"stream_message","data":{
        "type":"assistant","session_id":"cs-regression","uuid":uuid,"message":{"content":[{"type":"text","text":uuid}]}
    }})
}

/// Parks the turn for one deploy and cuts its output for another one, normally the same.
fn park(emit: &dyn Fn(Value), parked: u64, cut: u64) {
    emit(json!({"type":"event","event":"hot_parked","data":{"deploy_id":parked}}));
    emit(json!({"type":"event","event":"hot_fence","data":{"deploy_id":cut}}));
}

fn handed_over(event: &Result<BackendEvent, ProviderError>) -> Option<&Value> {
    match event {
        Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "keeper_fence" => {
            Some(&item.payload)
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_parked_turn_goes_on_in_the_next_server_which_replaces_the_process_once_it_is_idle() {
    let old_bridge = json!({"session_id":"cs-regression","state":"Idle","pending":{"requests":[],"open_tools":[]}});
    let mut drained_long_ago = old_bridge.clone();
    drained_long_ago["last_turn_summary"] = json!({"at_ms":1});
    let cases = [
        (json!({"session_id":"cs-regression","hot_replace_ready":true}), false, true),
        (json!({"session_id":"cs-regression","hot_replace_ready":false}), false, false),
        (json!({"session_id":"another","hot_replace_ready":true}), false, false),
        (drained_long_ago.clone(), false, true),
        (drained_long_ago, true, false),
        (old_bridge, false, false),
    ];
    for (status, background_task, replaced) in cases {
        let answer = status.clone();
        let runner = Arc::new(HotRunner(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            match req["op"].as_str().unwrap() {
                "initialize" => regression_init(req, emit),
                "status" => emit(json!({"type":"response","id":req["id"],"ok":true,"result":answer})),
                "send_turn" => {
                    regression_ack(req, emit);
                    if req["params"]["prompt"] == "first" {
                        emit(assistant_text("middle"));
                        park(emit, 7, 7);
                    } else {
                        regression_complete(emit, "next");
                    }
                }
                _ => regression_ack(req, emit),
            }
        }))));
        let turn = |bridge: &ClaudeBridge, run: &str| {
            let cancel = CancellationToken::new();
            bridge.run_turn("hot", run, "haiku", ".", vec![], run, None, ThinkingLevel::Low, cancel)
        };
        let old = ClaudeBridge::with_runner(regression_config(), runner.clone());
        let mut stream = turn(&old, "first").await.unwrap();
        let fence = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(30), next_item(&mut stream)).await;
            if let Some(fence) = handed_over(&event.unwrap().expect("the turn goes on")) {
                break fence.clone();
            }
        };
        assert_eq!(fence["deploy_id"], 7);
        let batch: ClaudeRunningBatch = serde_json::from_value(fence["provider"].clone()).unwrap();
        old.hot_preserve("hot", "first").unwrap();
        let before = runner.0.recorded_rpcs.lock().unwrap().len();

        let new = ClaudeBridge::with_runner(regression_config(), runner.clone());
        let prepared = new.prepare_running_batch("hot").unwrap();
        let rest = new.attach_running_batch(batch, prepared, ClaudeMcpSessionEnv::default(), CancellationToken::new());
        let rest = rest.await.unwrap();
        assert_eq!(new.active_turn_run_id("hot").as_deref(), Some("first"));
        let stdout = runner.0.stdout_control.lock().unwrap().clone().unwrap();
        let emit = |frame: Value| stdout.send(format!("{frame}\n").into_bytes()).unwrap();
        emit(assistant_text("middle"));
        if background_task {
            emit(json!({"type":"event","event":"stream_message","data":{"type":"system","session_id":"cs-regression",
                "subtype":"background_tasks_changed","tasks":[{"task_id":"still-running"}]}}));
        }
        regression_complete(&emit, "last");
        let events = regression_drain(rest).await;
        assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
        assert_eq!(new.session_observed_anchors("hot"), ["middle", "last"]);
        assert!(!new.has_active_turn("hot"));

        let events = regression_drain(turn(&new, "second").await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{status}: {events:?}");
        assert_eq!(new.session_observed_anchors("hot"), ["middle", "last", "next"], "{status}");
        let sent = runner.0.recorded_rpcs.lock().unwrap().clone();
        let reused = sent[..before].iter().any(|rpc| rpc["id"] == sent[before]["id"]);
        assert!(!reused, "a late answer to the old server must not match");
        let ops: Vec<_> = sent[before..].iter().map(|rpc| rpc["op"].as_str().unwrap()).collect();
        let expected: &[&str] =
            if replaced { &["status", "initialize", "send_turn"] } else { &["status", "send_turn"] };
        assert_eq!(ops, expected, "{status}");
    }
}

/// Everything that the release before wrote is still read, and written under the same name.
#[test]
fn a_turn_that_the_release_before_handed_over_is_understood() {
    fn compare(old: &Value, new: &Value, path: &str, lost: &mut Vec<String>) {
        let Some(fields) = old.as_object() else {
            return if old != new {
                lost.push(format!("{path}: {old} became {new}"))
            };
        };
        for (name, value) in fields {
            match new.get(name) {
                Some(now) => compare(value, now, &format!("{path}.{name}"), lost),
                None => lost.push(format!("{path}.{name} is gone")),
            }
        }
    }
    let old: Value = serde_json::from_str(include_str!("fixtures/handed_over_claude_turn.json")).unwrap();
    let batch: ClaudeRunningBatch = serde_json::from_value(old.clone()).unwrap();
    let mut lost = Vec::new();
    compare(&old, &serde_json::to_value(&batch).unwrap(), "turn", &mut lost);
    assert!(lost.is_empty(), "{lost:#?}");
}

#[tokio::test]
async fn a_turn_changes_hands_only_in_the_middle_and_for_the_deploy_that_parked_it() {
    let result = |is_error: bool| json!({"type":"event","event":"turn_completed","data":{"session_id":"cs-regression","is_error":is_error}});
    let fault = json!({"type":"event","event":"state_changed","data":{"to":"Failed"}});
    let cases = [
        ("in the middle", vec![assistant_text("a")], 7, true),
        ("parked for another deploy", vec![assistant_text("a")], 6, false),
        ("before the native session is known", vec![], 7, false),
        ("after the result", vec![assistant_text("a"), result(false)], 7, false),
        ("after an error result", vec![assistant_text("a"), result(true)], 7, false),
        ("after a fault", vec![assistant_text("a"), fault], 7, false),
    ];
    for (case, frames, parked, changes_hands) in cases {
        let runner = MockClaudeBridgeRunner::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap() {
            "initialize" => regression_init(req, emit),
            "send_turn" => {
                regression_ack(req, emit);
                frames.iter().cloned().for_each(emit);
                park(emit, parked, 7);
                regression_complete(emit, "end");
            }
            _ => regression_ack(req, emit),
        }));
        let bridge = ClaudeBridge::with_runner(regression_config(), Arc::new(HotRunner(runner)));
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn("cut", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel);
        let events = regression_drain(turn.await.unwrap()).await;
        assert_eq!(events.iter().any(|event| handed_over(event).is_some()), changes_hands, "{case}: {events:?}");
    }

    let runner = MockClaudeBridgeRunner::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => regression_init(req, emit),
        "interrupt" => {
            park(emit, 7, 7);
            regression_complete(emit, "end");
        }
        _ => {
            regression_ack(req, emit);
            emit(assistant_text("a"));
        }
    }));
    let bridge = ClaudeBridge::with_runner(regression_config(), Arc::new(HotRunner(runner)));
    let cancel = CancellationToken::new();
    let turn = bridge.run_turn("cut", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel.clone());
    let turn = turn.await.unwrap();
    cancel.cancel();
    let events = regression_drain(turn).await;
    assert!(matches!(events.last(), Some(Err(ProviderError::Cancelled))), "{events:?}");
    assert!(!events.iter().any(|event| handed_over(event).is_some()), "being cancelled: {events:?}");
}

#[tokio::test]
async fn every_option_of_a_turn_reaches_the_bridge() {
    let runner =
        Arc::new(HotRunner(MockClaudeBridgeRunner::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
            "initialize" => regression_init(req, emit),
            "send_turn" | "rewind" => {
                regression_ack(req, emit);
                emit(json!({"type":"event","event":"warning","data":{"code":"TAIL_STRIP_RESTORED","message":""}}));
                regression_complete(emit, "anchor-1");
            }
            _ => regression_ack(req, emit),
        }))));
    let home = TempDir::new("params");
    let config = ClaudeBridgeConfig {
        cli_executable: Some("claude-cli".into()),
        claude_config_dir: Some(home.path.clone()),
        ..regression_config()
    };
    let bridge = ClaudeBridge::with_runner(config, runner.clone());
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}});
    let everything = ClaudeTurnOptions {
        image_content: vec![image.clone()],
        effort_levels: Some(vec![ThinkingLevel::Low, ThinkingLevel::High]),
        restore_session_id: Some("cs-regression".to_owned()),
        system_squash: Some("the old turns".to_owned()),
        streaming_input: false,
        poll_quota: true,
        cache_ttl_secs: Some(3600),
        context_handoff: Some(ClaudeContextHandoff(json!({"at":0.8}))),
        input_boundary_endpoint: Some("http://127.0.0.1:1/boundary".to_owned()),
        team_updates_endpoint: Some("http://127.0.0.1:1/team".to_owned()),
        team_resume: true,
        team_root: true,
        ..ClaudeTurnOptions::with_thinking(ThinkingLevel::High)
    };
    let everything = ClaudeTurnOptions { mcp_env: regression_tool_options(Arc::default()).mcp_env, ..everything };
    let rewind = ClaudeTurnOptions {
        resume_session_at: Some("anchor-1".to_owned()),
        ..ClaudeTurnOptions::with_thinking(ThinkingLevel::Low)
    };
    for (run, options) in [("first", everything), ("second", rewind)] {
        let layers = vec!["layer one".to_owned(), "layer two".to_owned()];
        let turn = bridge.run_turn_with_options(
            "all",
            run,
            "claude-opus-5-5",
            ".",
            layers,
            "go",
            options,
            CancellationToken::new(),
        );
        let events = regression_drain(turn.await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }
    let sent = runner.0.recorded_rpcs.lock().unwrap().clone();
    let params = |op: &str| sent.iter().find(|rpc| rpc["op"] == op).unwrap()["params"].clone();
    let (mut start, mut first) = (params("initialize"), params("send_turn"));
    for key in ["mcp_servers", "mcp_config_path"] {
        let (at_start, in_turn) = (start[key].take(), first[key].take());
        assert!(!at_start.is_null(), "{key}");
        assert_eq!(at_start, in_turn, "{key}");
    }
    let expected_start = json!({
        "cwd": ".",
        "cli_executable": "claude-cli",
        "enable_thinking_tail_strip": true,
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "mcp_servers": null,
        "mcp_config_path": null,
    });
    assert_eq!(start, expected_start);
    let expected_first = json!({
        "prompt": [{"type":"text","text":"[Rewind-Squash Summary]\nthe old turns\n\ngo"}, image],
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "streaming_input": true,
        "turn_id": "first",
        "poll_quota": true,
        "quota_run_id": "first",
        "effort": "high",
        "max_thinking_tokens": 8192,
        "env": {"CLAUDE_CODE_PROMPT_CACHE_TTL": "1h"},
        "context_handoff": {"at": 0.8},
        "input_boundary_endpoint": "http://127.0.0.1:1/boundary",
        "team_updates_endpoint": "http://127.0.0.1:1/team",
        "team_resume": true,
        "team_root": true,
        "mcp_servers": null,
        "mcp_config_path": null,
    });
    assert_eq!(first, expected_first);
    let transcript = resolve_claude_transcript_path("cs-regression", Path::new("."), Some(&home.path)).unwrap();
    let expected_second = json!({
        "prompt": "go",
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "streaming_input": true,
        "turn_id": "second",
        "poll_quota": false,
        "effort": "low",
        "max_thinking_tokens": 1024,
        "resume_session_at": "anchor-1",
        "transcript_path": transcript,
        "tail_strip_guard": {"strikes": 1, "cooldown_turns_remaining": 0},
    });
    assert_eq!(params("rewind"), expected_second);
}

#[tokio::test]
async fn old_turn_timeout_kills_and_reaps_before_channel_handoff() {
    let killed = Arc::new(AtomicBool::new(false));
    let check_killed = killed.clone();
    let token_slot = Arc::new(Mutex::new(None::<CancellationToken>));
    let check_token = token_slot.clone();
    let mut mock = MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
        match req["op"].as_str().unwrap_or("") {
            "initialize" => regression_init(req, emit),
            "send_turn" => {
                if req["params"]["prompt"] == "next" {
                    assert!(check_killed.load(Ordering::Acquire), "old process must be killed before new send_turn");
                    assert!(check_token.lock().unwrap().as_ref().unwrap().is_cancelled());
                }
                regression_ack(req, emit);
                if req["params"]["prompt"] == "next" {
                    regression_complete(emit, "new-anchor");
                }
            }
            // No interrupt response: the old turn remains in its control RPC beyond handoff timeout.
            "interrupt" => {}
            _ => regression_ack(req, emit),
        }
    }));
    mock.killed = killed.clone();
    let runner = Arc::new(mock);
    let mut cfg = regression_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(6);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let old = bridge
        .run_turn_with_options(
            "handoff",
            "old",
            "haiku",
            ".",
            vec![],
            "hang",
            regression_tool_options(token_slot),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let new = bridge
        .run_turn("handoff", "new", "haiku", ".", vec![], "next", None, ThinkingLevel::Low, CancellationToken::new())
        .await
        .unwrap();
    assert!(regression_drain(old).await.iter().any(Result::is_err));
    assert!(regression_drain(new)
        .await
        .iter()
        .any(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("handoff");
}

#[tokio::test]
async fn every_failed_turn_exit_cancels_host_tool_token() {
    for mode in ["eof", "fault", "fault_without_error", "idle_without_result", "rpc_rejected", "timeout"] {
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                regression_init(req, emit);
                return;
            }
            if req["op"] == "send_turn" {
                if mode == "rpc_rejected" {
                    emit(
                        json!({"type":"response","id":req["id"],"ok":false,"error":{"code":"REJECTED","message":"not idle"}}),
                    );
                    return;
                }
                regression_ack(req, emit);
                match mode {
                    "eof" => emit(Value::Null),
                    "fault" => {
                        emit(json!({"type":"event","event":"state_changed","data":{"to":"Uncertain"}}));
                        emit(
                            json!({"type":"event","event":"error","data":{"fatal":true,"code":"TOOL_STREAM_BROKEN","message":"tool in flight"}}),
                        );
                    }
                    "fault_without_error" => {
                        emit(json!({"type":"event","event":"state_changed","data":{"to":"Failed"}}))
                    }
                    "idle_without_result" => emit(json!({"type":"event","event":"state_changed","data":{"to":"Idle"}})),
                    _ => {}
                }
            }
        })));
        let mut cfg = regression_config();
        if mode == "timeout" {
            cfg.turn_timeout = std::time::Duration::from_millis(30);
        }
        let bridge = ClaudeBridge::with_runner(cfg, runner);
        let slot = Arc::new(Mutex::new(None));
        let result = bridge
            .run_turn_with_options(
                format!("tools-{mode}"),
                "run",
                "haiku",
                ".",
                vec![],
                "go",
                regression_tool_options(slot.clone()),
                CancellationToken::new(),
            )
            .await;
        match result {
            Ok(stream) => assert!(regression_drain(stream).await.iter().any(Result::is_err), "{mode}"),
            Err(_) => assert_eq!(mode, "rpc_rejected"),
        }
        assert!(
            slot.lock().unwrap().as_ref().expect("token installed before launch").is_cancelled(),
            "{mode} left a host tool running"
        );
    }
}

#[tokio::test]
async fn terminal_fault_preserves_real_error_and_next_request_rebuilds_without_old_anchors() {
    for fault in ["Failed", "Uncertain"] {
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                regression_init(req, emit);
                return;
            }
            regression_ack(req, emit);
            if req["op"] == "send_turn" {
                if req["params"]["prompt"] == "fault" {
                    emit(json!({"type":"event","event":"state_changed","data":{"to":fault}}));
                    // Deliberately separate writes so draining only the already queued frames cannot pass.
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    emit(json!({"type":"event","event":"error","data":{
                        "fatal":true,"code":"SDK_SPECIFIC_ERROR","message":"actual SDK diagnostic"
                    }}));
                } else {
                    regression_complete(emit, req["params"]["prompt"].as_str().unwrap());
                }
            }
        })));
        let bridge = ClaudeBridge::with_runner(regression_config(), runner.clone());
        for prompt in ["seed", "fault"] {
            let items = regression_drain(
                bridge
                    .run_turn(
                        "fault-session",
                        prompt,
                        "haiku",
                        ".",
                        vec![],
                        prompt,
                        None,
                        ThinkingLevel::Low,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            if prompt == "fault" {
                let errors: Vec<_> = items.iter().filter_map(|i| i.as_ref().err()).collect();
                assert_eq!(errors.len(), 1, "{items:?}");
                let error = errors[0].to_string();
                assert!(error.contains("SDK_SPECIFIC_ERROR") && error.contains("actual SDK diagnostic"), "{error}");
            }
        }
        assert!(runner.killed.load(Ordering::Acquire));
        assert!(bridge.session_observed_anchors("fault-session").is_empty());
        regression_drain(
            bridge
                .run_turn(
                    "fault-session",
                    "new",
                    "haiku",
                    ".",
                    vec![],
                    "new-anchor",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
        assert_eq!(bridge.session_observed_anchors("fault-session"), vec!["new-anchor"]);
        bridge.close_session("fault-session");
    }
}

#[tokio::test]
async fn auto_strip_failure_diagnostics_and_success_event_precede_finished() {
    for fails in [false, true] {
        let tmp = TempDir::new(if fails { "strip_failure" } else { "strip_success" });
        let root = tmp.path.join("config");
        let dir = root.join("projects").join(compute_claude_project_slug(&tmp.path));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cs-regression.jsonl"), "{}\n").unwrap();
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            match req["op"].as_str().unwrap_or("") {
                "initialize" => regression_init(req, emit),
                "send_turn" => {
                    regression_ack(req, emit);
                    regression_complete(emit, "strip-anchor");
                }
                "strip_tail" => {
                    if fails {
                        emit(json!({"type":"event","event":"warning","data":{
                            "code":"TAIL_STRIP_VERIFICATION_FAILED_RESTORED","message":"disk verification failed; restored backup"
                        }}));
                        emit(
                            json!({"type":"response","id":req["id"],"ok":false,"error":{"code":"STRIP_VERIFY","message":"verify failed"}}),
                        );
                    } else {
                        emit(
                            json!({"type":"event","event":"tail_stripped","data":{"changed":true,"strippedBlocks":2,"droppedEntries":1}}),
                        );
                        regression_ack(req, emit);
                    }
                }
                _ => regression_ack(req, emit),
            }
        })));
        let mut cfg = regression_config();
        cfg.auto_strip_tail_on_idle = true;
        cfg.claude_config_dir = Some(root);
        let bridge = ClaudeBridge::with_runner(cfg, runner);
        let items = regression_drain(
            bridge
                .run_turn(
                    "strip",
                    "run",
                    "haiku",
                    tmp.path.to_string_lossy().into_owned(),
                    vec![],
                    "go",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        let diagnostic = items.iter().position(|i| if fails {
            matches!(i, Ok(BackendEvent::Warning {message}) if message.contains("TAIL_STRIP_VERIFICATION_FAILED_RESTORED") && message.contains("restored backup"))
        } else { matches!(i, Ok(BackendEvent::StateChanged {state}) if state == "tail_stripped:2:1") }).expect("strip event was lost");
        let finished =
            items.iter().position(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))).unwrap();
        assert!(diagnostic < finished);
        bridge.close_session("strip");
    }
}

#[tokio::test]
async fn a_panic_in_the_task_of_a_turn_costs_this_turn_but_not_the_session() {
    struct Runner {
        inner: MockClaudeBridgeRunner,
        asked: AtomicUsize,
    }
    impl ClaudeBridgeRunner for Runner {
        fn supports_hot_attach(&self) -> bool {
            // The start of the first turn asks, then its task does when it strips the tail.
            assert_ne!(self.asked.fetch_add(1, Ordering::AcqRel), 1, "a bug in the turn");
            false
        }
        fn spawn(
            &self,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            self.inner.spawn(node, script, cwd, env)
        }
    }
    let inner = MockClaudeBridgeRunner::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => regression_init(req, emit),
        "send_turn" => {
            regression_ack(req, emit);
            regression_complete(emit, "anchor");
        }
        _ => regression_ack(req, emit),
    }));
    let runner = Arc::new(Runner { inner, asked: AtomicUsize::new(0) });
    let mut cfg = regression_config();
    cfg.auto_strip_tail_on_idle = true;
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let turn = |run: &str| {
        let cancel = CancellationToken::new();
        bridge.run_turn("panic", run, "haiku", ".", vec![], run, None, ThinkingLevel::Low, cancel)
    };

    let events = regression_drain(turn("first").await.unwrap()).await;
    // A stream that only ends looks like a complete answer to the runtime.
    assert!(matches!(events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))), "{events:?}");
    assert!(bridge.hot_active_turns().is_empty(), "a hot deploy would wait for this turn");

    let events = regression_drain(turn("second").await.unwrap()).await;
    assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
    assert!(runner.inner.killed.load(Ordering::Acquire), "nobody follows the first process any more");
    let started = runner.inner.recorded_rpcs.lock().unwrap().iter().filter(|rpc| rpc["op"] == "initialize").count();
    assert_eq!(started, 2);
}

#[test]
fn cache_miss_warning_and_summary_emit_exactly_one_warning_in_either_order() {
    let warning = json!({"type":"event","event":"warning","data":{"code":"TAIL_STRIP_CACHE_MISS_DEGRADED","message":"cache dropped"}});
    let summary = json!({"type":"event","event":"turn_completed","data":{"cache_check":{"degrade":true,"reason":"cache dropped"}}});
    for values in [[&warning, &summary], [&summary, &warning]] {
        let mut parser = ClaudeStreamParser::new();
        let items: Vec<_> = values.into_iter().flat_map(|v| parser.feed_value(v)).collect();
        assert_eq!(items.iter().filter(|i| matches!(i, Ok(BackendEvent::Warning {message}) if message.contains("TAIL_STRIP_CACHE_MISS_DEGRADED"))).count(), 1);
        assert!(parser.is_tail_strip_degraded());
        assert_eq!(parser.tail_strip_degrade_reason(), Some("cache dropped"));
    }
}

#[tokio::test]
async fn hard_cancel_discards_old_whitelist_and_rebuilt_process_rejects_stale_anchor() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(|req, emit| {
        if req["op"] == "initialize" {
            regression_init(req, emit);
            return;
        }
        regression_ack(req, emit);
        if req["op"] == "send_turn" {
            if req["params"]["prompt"] == "hang" {
                emit(json!({"type":"event","event":"stream_message","data":{
                    "type":"assistant","session_id":"cs-regression","uuid":"middle-anchor",
                    "message":{"content":[{"type":"text","text":"before tool"}]}
                }}));
                emit(json!({"type":"event","event":"stream_message","data":{
                    "type":"assistant","uuid":"open-tool-anchor",
                    "message":{"content":[{"type":"tool_use","id":"tu","name":"read","input":{}}]}
                }}));
            } else {
                regression_complete(emit, "fresh-anchor");
            }
        }
    })));
    let bridge = ClaudeBridge::with_runner(regression_config(), runner.clone());
    let mut stream = bridge
        .run_turn(
            "hard-cancel",
            "old",
            "haiku",
            ".",
            vec![],
            "hang",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(item) = next_item(&mut stream).await {
            if matches!(item, Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(bridge.session_observed_anchors("hard-cancel"), vec!["middle-anchor"]);
    assert!(bridge.signal_session_cancel("hard-cancel"));
    assert!(bridge.signal_session_cancel("hard-cancel"));
    assert!(regression_drain(stream).await.iter().any(|i| matches!(i, Err(ProviderError::Cancelled))));
    assert!(bridge.session_observed_anchors("hard-cancel").is_empty());
    assert_eq!(bridge.session_safe_rewind_anchor("hard-cancel"), None);
    regression_drain(
        bridge
            .run_turn(
                "hard-cancel",
                "new",
                "haiku",
                ".",
                vec![],
                "fresh",
                None,
                ThinkingLevel::Low,
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bridge.session_observed_anchors("hard-cancel"), vec!["fresh-anchor"]);
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("hard-cancel");
}

/// Polls for something that a background thread does.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn second_cancel_kills_a_bridge_that_does_not_answer_the_interrupt() {
    let interrupted = Arc::new(tokio::sync::Notify::new());
    let signal = interrupted.clone();
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| match req["op"].as_str() {
        Some("initialize") => regression_init(req, emit),
        Some("interrupt") => signal.notify_one(),
        _ => regression_ack(req, emit),
    })));
    let mut cfg = regression_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(30);
    cfg.shutdown_timeout = std::time::Duration::from_secs(30);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let (session, run, cancel) = ("deaf", "run", CancellationToken::new());
    let turn = bridge.run_turn(session, run, "haiku", ".", vec![], "wait", None, ThinkingLevel::Low, cancel);
    let stream = turn.await.unwrap();
    assert!(bridge.signal_session_cancel(session));
    interrupted.notified().await;
    assert!(bridge.signal_session_cancel(session));
    let items = tokio::time::timeout(std::time::Duration::from_secs(5), regression_drain(stream)).await;
    let items = items.expect("the second cancel must not wait for the interrupt");
    assert!(matches!(items.last(), Some(Err(ProviderError::Cancelled))), "{items:?}");
    assert!(runner.killed.load(Ordering::Acquire));
}

#[tokio::test]
async fn the_end_of_a_run_can_be_awaited() {
    let limit = std::time::Duration::from_secs(10);
    let runner = MockClaudeBridgeRunner::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => regression_init(req, emit),
        "interrupt" => regression_complete(emit, "end"),
        _ => regression_ack(req, emit),
    }));
    let config = ClaudeBridgeConfig { shutdown_timeout: limit * 3, ..regression_config() };
    let bridge = ClaudeBridge::with_runner(config, Arc::new(runner));
    let cancel = CancellationToken::new();
    let turn = bridge.run_turn("s", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel);
    let _events = turn.await.unwrap();
    for (session, run) in [("s", "another"), ("another", "run")] {
        tokio::time::timeout(limit, bridge.turn_settled(session, run)).await.expect("nothing to wait for");
    }
    let soon = std::time::Duration::from_millis(50);
    assert!(tokio::time::timeout(soon, bridge.turn_settled("s", "run")).await.is_err(), "it still runs");
    assert!(bridge.signal_session_cancel("s"));
    tokio::time::timeout(limit, bridge.turn_settled("s", "run")).await.expect("the run is over");
    assert!(!bridge.has_active_turn("s"));
}

#[tokio::test]
async fn a_session_that_is_closed_or_cancelled_while_its_process_starts_gets_no_turn() {
    for closed in [true, false] {
        let starting = Arc::new(tokio::sync::Notify::new());
        let signal = starting.clone();
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            assert_eq!(req["op"], "initialize", "the turn must not start");
            signal.notify_one();
            wait.lock().unwrap().recv().unwrap();
            regression_init(req, emit);
        })));
        let config = ClaudeBridgeConfig { init_timeout: std::time::Duration::from_secs(30), ..regression_config() };
        let bridge = ClaudeBridge::with_runner(config, runner.clone());
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn("s", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel.clone());
        let turn = tokio::spawn(turn);
        starting.notified().await;
        if closed {
            bridge.close_session("s");
        } else {
            cancel.cancel();
        }
        release.send(()).unwrap();
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)), "closed: {closed}");
        assert!(runner.killed.load(Ordering::Acquire), "closed: {closed}");
    }
}

#[tokio::test]
async fn dropped_startup_rpc_future_releases_channel_and_kills_accepted_query() {
    let accepted = Arc::new(tokio::sync::Notify::new());
    let signal = accepted.clone();
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            regression_init(req, emit);
        } else if req["op"] == "send_turn" && req["params"]["prompt"] == "lose response" {
            // Accepted query has produced output, but its RPC response never arrives.
            emit(json!({"type":"event","event":"stream_message","data":{
                "type":"assistant","uuid":"orphan","message":{"content":[{"type":"text","text":"started"}]}
            }}));
            signal.notify_one();
        } else {
            regression_ack(req, emit);
            if req["op"] == "send_turn" {
                regression_complete(emit, "recovered");
            }
        }
    })));
    let mut cfg = regression_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(30);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let token = Arc::new(Mutex::new(None));
    let mut start = bridge.run_turn_with_options(
        "drop-start",
        "abandoned",
        "haiku",
        ".",
        vec![],
        "lose response",
        regression_tool_options(token.clone()),
        CancellationToken::new(),
    );
    tokio::select! {
        biased;
        _ = accepted.notified() => {},
        result = &mut start => panic!("must still be awaiting RPC: {}", result.is_ok()),
        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("send_turn not received"),
    }
    drop(start);
    until("drop must stop the accepted query", || runner.killed.load(Ordering::Acquire)).await;
    assert!(token.lock().unwrap().as_ref().unwrap().is_cancelled());
    assert!(!bridge.has_active_turn("drop-start"));
    let recovered = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        bridge.run_turn(
            "drop-start",
            "retry",
            "haiku",
            ".",
            vec![],
            "retry",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(regression_drain(recovered)
        .await
        .iter()
        .any(|item| matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("drop-start");
}

#[tokio::test]
async fn a_rewind_passed_with_a_turn_survives_the_loss_of_the_bridge_process() {
    // Test both loss detected at the next start and prior background fault cleanup.
    for background_cleanup in [false, true] {
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                regression_init(req, emit);
                return;
            }
            regression_ack(req, emit);
            if req["op"] == "send_turn" || req["op"] == "rewind" {
                if req["params"]["prompt"] == "fail after reservation" {
                    wait.lock().unwrap().recv().unwrap();
                    emit(json!({"type":"event","event":"error","data":{
                        "fatal":true,"code":"SDK_BROKEN","message":"process no longer usable"
                    }}));
                } else {
                    regression_complete(emit, "reserved-anchor");
                }
            }
        })));
        let tmp = TempDir::new("reserved_anchor");
        let mut config = regression_config();
        config.claude_config_dir = Some(tmp.path.clone());
        let cwd = std::env::current_dir().unwrap();
        let transcript =
            resolve_claude_transcript_path("cs-regression", &cwd, config.claude_config_dir.as_deref()).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        write_rewind_transcript(&transcript, "cs-regression", "reserved-anchor");
        let bridge = ClaudeBridge::with_runner(config, runner.clone());
        regression_drain(
            bridge
                .run_turn(
                    "reserved",
                    "seed",
                    "haiku",
                    cwd.to_string_lossy().into_owned(),
                    vec![],
                    "seed",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        let fault_stream = if background_cleanup {
            Some(
                bridge
                    .run_turn(
                        "reserved",
                        "fault",
                        "haiku",
                        cwd.to_string_lossy().into_owned(),
                        vec![],
                        "fail after reservation",
                        None,
                        ThinkingLevel::Low,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        if let Some(stream) = fault_stream {
            release.send(()).unwrap();
            assert!(regression_drain(stream).await.iter().any(Result::is_err));
        } else {
            runner.stdout_control.lock().unwrap().as_ref().unwrap().send(Vec::new()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while !bridge.session_observed_anchors("reserved").is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }
        let before = runner.recorded_rpcs.lock().unwrap().len();
        let mut options = rewind_to("reserved-anchor", "accepted summary");
        options.restore_session_id = Some("cs-regression".to_owned());
        let result = bridge
            .run_turn_with_options(
                "reserved",
                "rewind-after-loss",
                "haiku",
                cwd.to_string_lossy().into_owned(),
                vec![],
                "next",
                options,
                CancellationToken::new(),
            )
            .await;
        let events = regression_drain(result.unwrap()).await;
        assert!(events.iter().all(Result::is_ok));
        assert!(!events
            .iter()
            .any(|e| matches!(e,Ok(BackendEvent::Warning{message}) if message.contains("REWIND_RECOVERED"))));
        let calls = runner.recorded_rpcs.lock().unwrap()[before..].to_vec();
        let init = calls.iter().find(|r| r["op"] == "initialize").unwrap();
        assert_eq!(init["params"]["session_id"], "cs-regression");
        let resumed = calls.iter().find(|r| r["op"] == "rewind").unwrap();
        assert_eq!(resumed["params"]["resume_session_at"], "reserved-anchor");
        assert_eq!(resumed["params"]["transcript_path"], json!(transcript));
        assert!(resumed["params"]["prompt"].as_str().unwrap().contains("accepted summary"));
        assert!(!init["params"]["system_prompt"].as_str().unwrap_or("").contains("accepted summary"));
        assert!(!calls.iter().any(|r| r["op"] == "send_turn"));
        // The next turn continues after recovery.
        regression_drain(
            bridge
                .run_turn(
                    "reserved",
                    "explicit",
                    "haiku",
                    cwd.to_string_lossy().into_owned(),
                    vec![],
                    "continue normally",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        bridge.close_session("reserved");
    }
}

#[test]
fn split_thinking_entries_are_not_public_rewind_anchors() {
    let mut parser = ClaudeStreamParser::new();
    let items: Vec<_> =
        read_fixture("sanitized/12-tt-t1-tool.jsonl").lines().flat_map(|line| parser.feed_line(line)).collect();
    let anchors: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) => Some(backend_checkpoint_ref.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(anchors, vec!["a4c863c7-1574-4b0a-a7ee-38653a2dc1a6", "794f9bef-3486-4eed-be38-fc153b679671"]);
    assert_eq!(parser.observed_safe_anchors(), anchors);
    for kind in ["thinking", "redacted_thinking"] {
        let items = parser.feed_value(&json!({"type":"assistant","uuid":"pure-tail",
            "message":{"content":[{"type":kind,"thinking":"hidden","data":"hidden"}]}}));
        assert!(!items.iter().any(|i| matches!(i, Ok(BackendEvent::CheckpointCaptured { .. }))));
        assert_eq!(parser.last_assistant_uuid(), Some("pure-tail"));
        assert_eq!(parser.safe_rewind_anchor(), Some("794f9bef-3486-4eed-be38-fc153b679671"));
    }
}

/// The time limit of a turn is for silence: with frames coming in, a turn may take longer than turn_timeout.
#[tokio::test]
async fn claude_idle_pauses_for_silent_host_tool_and_restarts_after_it() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| match req["op"].as_str() {
        Some("initialize") => regression_init(req, emit),
        Some("send_turn") => regression_ack(req, emit),
        _ => {}
    })));
    let idle = std::time::Duration::from_millis(250);
    let mut config = regression_config();
    config.turn_timeout = idle;
    let bridge = ClaudeBridge::with_runner(config, runner);
    let activity = harness_providers::tool_activity::ToolActivity::default();
    let tool = activity.start();
    let mut options = ClaudeTurnOptions::default();
    options.mcp_env = Some(ClaudeMcpSessionEnv { tool_activity: activity, ..Default::default() });
    let mut stream = bridge
        .run_turn_with_options("silent-tool", "run", "haiku", ".", vec![], "go", options, CancellationToken::new())
        .await
        .unwrap();
    assert!(tokio::time::timeout(idle * 2, next_item(&mut stream)).await.is_err());
    drop(tool);
    assert!(tokio::time::timeout(idle / 2, next_item(&mut stream)).await.is_err());
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(30), next_item(&mut stream)).await.unwrap().unwrap();
    assert!(matches!(result, Err(ProviderError::Transport { message, .. }) if message.contains("timed out")));
}

/// A tool that runs on the host keeps a silent turn alive, but not one that is over anyway.
#[tokio::test]
async fn a_faulted_or_cancelled_turn_does_not_wait_for_a_running_tool() {
    let end = |faults: bool| async move {
        let runner = MockClaudeBridgeRunner::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap() {
            "initialize" => regression_init(req, emit),
            "interrupt" => {}
            _ => {
                regression_ack(req, emit);
                if faults {
                    emit(json!({"type":"event","event":"state_changed","data":{"to":"Failed"}}));
                }
            }
        }));
        let bridge = ClaudeBridge::with_runner(regression_config(), Arc::new(runner));
        let activity = harness_providers::tool_activity::ToolActivity::default();
        let _tool = activity.start();
        let mut options = ClaudeTurnOptions::default();
        options.mcp_env = Some(ClaudeMcpSessionEnv { tool_activity: activity, ..Default::default() });
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn_with_options("s", "run", "haiku", ".", vec![], "go", options, cancel.clone());
        let turn = turn.await.unwrap();
        if !faults {
            cancel.cancel();
        }
        regression_drain(turn).await.pop().unwrap().unwrap_err()
    };
    let (faulted, cancelled) = tokio::join!(end(true), end(false));
    assert!(faulted.to_string().contains("terminal fault state"), "{faulted}");
    assert!(matches!(cancelled, ProviderError::Cancelled), "{cancelled}");
}

#[tokio::test]
async fn turn_timeout_is_idle_based_while_frames_keep_arriving() {
    let runner = Arc::new(MockClaudeBridgeRunner::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            regression_init(req, emit);
        } else if req["op"] == "send_turn" {
            regression_ack(req, emit);
            for i in 0..6 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                emit(
                    json!({"type":"event","event":"stream_message","data":{"type":"assistant","message":{"id":format!("m{i}"),"usage":{"input_tokens":1,"output_tokens":1}}}}),
                );
            }
            regression_complete(emit, "anchor-idle");
        }
    })));
    let mut config = regression_config();
    config.turn_timeout = std::time::Duration::from_millis(250);
    let bridge = ClaudeBridge::with_runner(config, runner);
    let stream = bridge
        .run_turn_with_options(
            "idle-timeout",
            "run",
            "haiku",
            ".",
            vec![],
            "go",
            ClaudeTurnOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let items = regression_drain(stream).await;
    assert!(
        !items
            .iter()
            .any(|i| matches!(i, Err(ProviderError::Transport { message, .. }) if message.contains("timed out"))),
        "{items:?}"
    );
}

#[test]
fn d4_claude_history_restore_stable_after_soft_reject_and_hint() {
    let lines = vec![
        json!({"type": "system", "subtype": "init", "session_id": "claude-d4-restore-1"}).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-1",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_1",
                "model": "claude-sonnet-5-5",
                "content": [
                    {"type": "thinking", "thinking": "step 1", "signature": "sig-c-1"},
                    {"type": "tool_use", "id": "tu_soft_1", "name": "mcp__harness__run_code", "input": {"code": "await h.write('x.txt','1')"}}
                ]
            }
        }).to_string(),
        json!({
            "type": "user",
            "uuid": "u-user-1",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "tu_soft_1",
                    "is_error": false,
                    "content": json!({
                        "status": "behavior_soft_reject",
                        "code": "BEHAVIOR_SOFT_REJECT",
                        "rule": "high_context_stall"
                    }).to_string()
                }]
            }
        }).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-2",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_2",
                "model": "claude-sonnet-5-5",
                "content": [
                    {"type": "tool_use", "id": "tu_hint_2", "name": "mcp__harness__run_code", "input": {"code": "return await h.read('a.txt')"}}
                ]
            }
        }).to_string(),
        json!({
            "type": "user",
            "uuid": "u-user-2",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "tu_hint_2",
                    "is_error": false,
                    "content": json!({
                        "ok": true,
                        "value": {"lines": 1},
                        "_harness_hint": {"rule": "micro_hint_only", "phase": "warned"}
                    }).to_string()
                }]
            }
        }).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-3",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_3",
                "model": "claude-sonnet-5-5",
                "content": [{"type": "text", "text": "done"}]
            }
        }).to_string(),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "done"}).to_string(),
    ];

    let replay = |raw_lines: &[String]| {
        let mut parser = ClaudeStreamParser::new();
        let mut events = Vec::new();
        for line in raw_lines {
            events.extend(parser.feed_line(line).into_iter().map(|r| format!("{r:?}")));
        }
        (events, parser.safe_rewind_anchor().map(str::to_owned), parser.claude_session_id().map(str::to_owned))
    };

    let (ev1, anchor1, sid1) = replay(&lines);
    let (ev2, anchor2, sid2) = replay(&lines);
    assert_eq!(ev1, ev2, "reloaded Claude history events must be identical");
    assert_eq!(anchor1, anchor2);
    assert_eq!(sid1, sid2);
    assert_eq!(anchor1.as_deref(), Some("u-asst-3"), "closed tool_use/tool_result pairs must advance safe anchor");

    let mut p_check = ClaudeStreamParser::new();
    let tool_calls: Vec<String> = lines
        .iter()
        .flat_map(|l| p_check.feed_line(l))
        .filter_map(|ev| match ev {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, .. })) => Some(call_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls, vec!["tu_soft_1".to_owned(), "tu_hint_2".to_owned()]);
}

#[test]
fn hot_parser_checkpoint_does_not_repeat_the_previous_assistant_snapshot() {
    fn assistant(text: &str) -> Value {
        json!({"type":"assistant","session_id":"native-test","uuid":"turn-u",
            "message":{"id":"message-a","content":[{"type":"text","text":text}]}})
    }
    let mut old = ClaudeStreamParser::new().with_defer_finished(true);
    let texts = |events: Vec<Result<BackendEvent, ProviderError>>| -> String {
        events
            .into_iter()
            .filter_map(|e| match e.unwrap() {
                BackendEvent::Model(ModelEvent::TextDelta { text }) => Some(text),
                _ => None,
            })
            .collect()
    };
    assert_eq!(texts(old.feed_value(&assistant("prefix"))), "prefix");
    // Builds before 1.0 also wrote two lists that nothing read.
    let mut batch = serde_json::to_value(&old).unwrap();
    batch["partial_text_blocks"] = json!([0]);
    batch["partial_thinking_blocks"] = json!([]);
    let mut new: ClaudeStreamParser = serde_json::from_value(batch).unwrap();
    assert_eq!(new.claude_session_id(), old.claude_session_id());
    assert_eq!(texts(new.feed_value(&assistant("prefix"))), "");
    assert_eq!(texts(new.feed_value(&assistant("prefix suffix"))), " suffix");
}

#[test]
fn hot_ready_reserves_the_existing_transport_without_spawning_reading_or_killing() {
    struct Unread;
    impl Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("pre-GO consumed the suffix")
        }
    }
    struct Runner;
    impl ClaudeBridgeRunner for Runner {
        fn supports_hot_attach(&self) -> bool {
            true
        }
        fn spawn(
            &self,
            _: &Path,
            _: &Path,
            _: &Path,
            _: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            panic!("a missing retained transport must not cause a new Claude turn")
        }
        fn attach_session(&self, s: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
            if s != "retained" {
                return Err(ProviderError::Protocol { message: "no retained bridge".into() });
            }
            Ok(SpawnedClaudeBridge {
                stdin: Box::new(std::io::sink()),
                stdout: Box::new(Unread),
                kill: Arc::new(|| panic!("aborted candidate killed the SDK")),
            })
        }
    }
    let bridge = ClaudeBridge::with_runner(ClaudeBridgeConfig::default(), Arc::new(Runner));
    assert!(bridge.prepare_running_batch("missing").is_err());
    drop(bridge.prepare_running_batch("retained").unwrap());
}

#[tokio::test]
async fn reset_waits_for_background_close_before_respawning_same_keeper_bridge() {
    // Mirrors the keeper: session:<id> stays registered until its kill (bridge_stop) runs.
    struct KeeperLike {
        inner: MockClaudeBridgeRunner,
        live: Arc<Mutex<std::collections::HashSet<String>>>,
    }
    impl ClaudeBridgeRunner for KeeperLike {
        fn spawn_session(
            &self,
            sid: &str,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            let id = format!("session:{sid}");
            if !self.live.lock().unwrap().insert(id.clone()) {
                return Err(ProviderError::Transport {
                    message: "Claude keeper: bridge already exists".into(),
                    retryable: false,
                });
            }
            let mut spawned = self.inner.spawn(node, script, cwd, env)?;
            let (inner_kill, live) = (spawned.kill.clone(), self.live.clone());
            spawned.kill = Arc::new(move || {
                inner_kill();
                live.lock().unwrap().remove(&id);
            });
            Ok(spawned)
        }
        fn spawn(
            &self,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            self.inner.spawn(node, script, cwd, env)
        }
    }
    let runner = Arc::new(KeeperLike {
        inner: MockClaudeBridgeRunner::new(Arc::new(|req, emit| match req["op"].as_str().unwrap_or("") {
            "initialize" => regression_init(req, emit),
            "send_turn" => {
                regression_ack(req, emit);
                regression_complete(emit, "anchor");
            }
            // The old bridge is slow to answer shutdown, so the close runs in the background for a while.
            "shutdown" => std::thread::sleep(std::time::Duration::from_millis(300)),
            _ => regression_ack(req, emit),
        })),
        live: Arc::default(),
    });
    let mut cfg = regression_config();
    cfg.shutdown_timeout = std::time::Duration::from_secs(2);
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    for prompt in ["first", "after-reset"] {
        let stream = bridge
            .run_turn("reset", prompt, "haiku", ".", vec![], prompt, None, ThinkingLevel::Low, CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("{prompt}: {e}"));
        assert!(regression_drain(stream)
            .await
            .iter()
            .any(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
        // Context handoff / model switch: drop the native conversation, then start right away.
        bridge.close_session("reset");
    }
}
