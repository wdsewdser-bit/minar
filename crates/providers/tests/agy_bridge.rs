use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context;
use std::time::{Duration, Instant, SystemTime};

use futures_core::Stream;
use harness_providers::agy_bridge::{
    ensure_harness_mcp_registered_with, parse_agy_usage_json, transcript_file_path, AgyBridge, AgyBridgeConfig,
    AgyCommandRunner, AgyMcpSessionEnv, AgyStreamParser, SpawnedAgyTurn, SystemAgyCommandRunner,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[test]
fn model_capacity_table_overrides_and_unknown_fallback() {
    use harness_providers::agy_bridge::{conversation_data_bytes, model_context_window};
    for model in ["gemini-4-carbon-high", "gemini-4-neon-high", "gemini-4-hydrogen-high"] {
        assert_eq!(model_context_window(model), 512_000);
    }
    for model in ["gemini-4-hydrogen-medium", "gemini-4-argon-medium", "unknown", "gemini-4-hydrogen-high-unknown"] {
        assert_eq!(model_context_window(model), 256_000);
    }
    let mut cfg = AgyBridgeConfig::default();
    cfg.context_windows.insert("custom".into(), 384_000);
    cfg.context_windows.insert("zero".into(), 0);
    let bridge = AgyBridge::new(cfg);
    assert_eq!(bridge.context_window("custom"), 384_000);
    assert_eq!(bridge.context_window("zero"), 256_000);
    let dir = TempDir::new("capacity-table");
    std::fs::create_dir(dir.path.join("nested")).unwrap();
    std::fs::write(dir.path.join("nested/data"), b"hello").unwrap();
    assert_eq!(conversation_data_bytes(&dir.path), 5);
    assert_eq!(conversation_data_bytes(&dir.path.join("missing")), 0);
    let brain = dir.path.join("brain");
    std::fs::create_dir_all(brain.join("conv")).unwrap();
    std::fs::create_dir_all(dir.path.join("conversations")).unwrap();
    std::fs::write(brain.join("conv/log"), b"12345").unwrap();
    std::fs::write(dir.path.join("conversations/conv.db"), b"1234567890").unwrap();
    let local = AgyBridge::new(AgyBridgeConfig { brain_dir: Some(brain), ..Default::default() });
    assert!(local.restore_conversation("test", "conv"));
    assert_eq!(local.session_data_bytes("test"), 15);
    assert_eq!(local.session_data_bytes("missing"), 0);
    assert!(local.restore_conversation("unsafe", "../elsewhere"));
    assert_eq!(local.session_data_bytes("unsafe"), 0);
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("harness_agy_test_{prefix}_{}_{}", std::process::id(), id));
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
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/agy/fixtures").join(rel)
}

fn read_fixture(rel: &str) -> String {
    std::fs::read_to_string(fixture_path(rel)).expect("read fixture")
}

async fn next_item<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx: &mut Context<'_>| Pin::new(&mut *s).poll_next(cx)).await
}

#[test]
fn parses_sanitized_lean_and_think_fixtures_and_dual_bucket_usage() {
    let lean = read_fixture("sanitized/01-lean.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut events = Vec::new();
    for line in lean.lines() {
        events.extend(parser.feed_line(line));
    }
    assert!(events
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) if backend_checkpoint_ref == "f7d5bff2-cdc9-4057-a260-84f0e83f7aef")));
    assert!(events
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "OK.")));
    let usage = events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage.input_tokens, 415);
    assert_eq!(usage.output_tokens, 43);
    assert_eq!(usage.reasoning_tokens, Some(37));
    assert!(!usage.cache_write_known, "AGY cache_write must be unknown");
    assert_eq!(usage.quota_bucket_id.as_ref().map(|b| b.as_str()), Some("agy:gemini"));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop"
    )));

    // Argon model maps to agy:argon
    let think = read_fixture("sanitized/01-think-t1.jsonl");
    let mut argon_parser = AgyStreamParser::new("gemini-4-argon-medium", "1.5.9", None);
    let mut argon_events = Vec::new();
    for line in think.lines() {
        argon_events.extend(argon_parser.feed_line(line));
    }
    let argon_usage = argon_events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("argon usage");
    assert_eq!(argon_usage.reasoning_tokens, Some(306));
    assert_eq!(argon_usage.quota_bucket_id.as_ref().map(|b| b.as_str()), Some("agy:argon"));
}

#[test]
fn maps_call_id_and_restores_call_mcp_tool_for_harness_and_other_servers() {
    // 1. Real w14d/q4-mcp-skip fixture (ServerName: "ptc")
    let q4 = read_fixture("w14d/q4-mcp-skip.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut events = Vec::new();
    for line in q4.lines() {
        events.extend(parser.feed_line(line));
    }
    let tc = events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, name, input })) => {
                Some((call_id.clone(), name.clone(), input.clone()))
            }
            _ => None,
        })
        .expect("tool call");
    assert_eq!(tc.0.as_str(), "100c264e-2b69-4918-93cc-2a2678974eab:2");
    assert_eq!(tc.1, "ptc/run_code");
    assert!(tc.2.get("code").is_some());

    // 2. Harness MCP server call restores to direct harness tool name ("write")
    let mut h_parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let line = serde_json::to_string(&json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": "conv-abc",
            "step_index": 7,
            "state": "ACTIVE",
            "step_type": "tool",
            "tool_name": "call_mcp_tool",
            "tool_info": {
                "name": "call_mcp_tool",
                "parameters": {
                    "ServerName": "harness",
                    "ToolName": "write",
                    "Arguments": { "path": "foo.txt", "content": "bar" }
                }
            }
        }
    }))
    .unwrap();
    let evs = h_parser.feed_line(&line);
    let restored = evs
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, name, input })) => {
                Some((call_id.as_str().to_owned(), name.clone(), input.clone()))
            }
            _ => None,
        })
        .expect("restored harness tool call");
    assert_eq!(restored.0, "conv-abc:7");
    assert_eq!(restored.1, "write");
    assert_eq!(restored.2, json!({ "path": "foo.txt", "content": "bar" }));
}

#[test]
fn reports_denied_actions_and_tolerates_unknown_events() {
    for rel in ["w14c/p2-cmd-default.jsonl", "w14c/p3-deny.jsonl", "w14d/q3-mcp-noskip.jsonl"] {
        let raw = read_fixture(rel);
        let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
        let mut events = Vec::new();
        for line in raw.lines() {
            events.extend(parser.feed_line(line));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(BackendEvent::Warning { message }) if message.contains("DENIED_ACTIONS"))),
            "expected DENIED_ACTIONS warning for {rel}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, native_finish_reason }))
                    if finish_reason == "denied" && native_finish_reason.as_deref() == Some("denied_actions")
            )),
            "expected denied finish for {rel}"
        );
    }

    // Unknown event & unknown step_type are tolerantly ignored
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    assert!(parser.feed_line(r#"{"event":"future_telemetry","foo":123}"#).is_empty());
    let evs = parser.feed_line(
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":1,"state":"DONE","step_type":"future_step"}}"#,
    );
    assert!(matches!(
        evs.first(),
        Some(Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref })) if backend_checkpoint_ref == "c1"
    ));
}

#[test]
fn detects_schema_drift_with_2kb_sample_and_agy_version() {
    // Case 1: exit 0 without result (e.g. truncated stream)
    let big_pad = "Z".repeat(4096);
    let mut p1 = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9-test", None);
    p1.feed_line(&format!(r#"{{"event":"init","conversation_id":"conv-drift","pad":"{big_pad}"}}"#));
    let tail = p1.finish_on_exit(Some(0), false, "");
    let err = tail.into_iter().find_map(Result::err).expect("expected SCHEMA_DRIFT error");
    let msg = err.to_string();
    assert!(msg.contains("SCHEMA_DRIFT"), "msg={msg}");
    assert!(msg.contains("1.5.9-test"), "msg={msg}");
    assert!(msg.contains("result"), "msg={msg}");
    let sample_part = msg.split("sample=").nth(1).unwrap_or("");
    assert!(sample_part.len() <= 2048, "sample exceeded 2KB: {}", sample_part.len());

    // Case 2: exit 0 with result that lacks init/conversation_id
    let mut p2 = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9-test", None);
    p2.feed_line(r#"{"event":"result","result":{"conversation_id":"","status":"SUCCESS","response":"hi"}}"#);
    let tail2 = p2.finish_on_exit(Some(0), false, "");
    let err2 = tail2.into_iter().find_map(Result::err).expect("expected SCHEMA_DRIFT for missing init/conversation_id");
    assert!(err2.to_string().contains("SCHEMA_DRIFT"));
    assert!(err2.to_string().contains("init/conversation_id"));
}

#[test]
fn parses_usage_fixture_into_gemini_and_argon_buckets() {
    let raw = read_fixture("w14p/usage.json");
    let snap = parse_agy_usage_json(&raw).expect("parse usage.json");
    assert_eq!(snap.gemini.bucket_id.as_str(), "agy:gemini");
    let g_5h = snap.gemini.five_hour.as_ref().expect("gemini 5h");
    assert!((g_5h.remaining_fraction - 0.7535403370857239).abs() < 1e-6);
    assert_eq!(g_5h.reset_time, "2026-11-16T02:03:19Z");
    let g_wk = snap.gemini.weekly.as_ref().expect("gemini weekly");
    assert!((g_wk.remaining_fraction - 0.4871891140937805).abs() < 1e-6);
    assert_eq!(g_wk.reset_time, "2026-11-22T11:03:19Z");

    assert_eq!(snap.argon.bucket_id.as_str(), "agy:argon");
    let a_wk = snap.argon.weekly.as_ref().expect("argon weekly");
    assert!((a_wk.remaining_fraction - 0.28697025775909424).abs() < 1e-6);
    assert_eq!(a_wk.reset_time, "2026-11-22T10:00:02Z");
}

#[test]
fn the_startup_cleanup_only_removes_agents_of_gone_sessions_of_this_database() {
    use harness_providers::agy_bridge::{cleanup_owned_harness_agents, write_owned_session_agent};
    let dir = TempDir::new("owned_agents");
    let owner = TempDir::new("owner");
    let foreign = TempDir::new("foreign_owner");
    for (sid, root) in
        [("live", owner.path.as_path()), ("orphan", owner.path.as_path()), ("foreign", foreign.path.as_path())]
    {
        write_owned_session_agent(dir.path.as_path(), sid, "keep bytes", Some(root)).unwrap();
    }
    write_owned_session_agent(dir.path.as_path(), "legacy", "legacy bytes", None).unwrap();
    write_owned_session_agent(dir.path.as_path(), "malformed", "malformed bytes", None).unwrap();
    std::fs::write(dir.path.join("harness-malformed/harness-owner.json"), "{").unwrap();
    write_owned_session_agent(dir.path.as_path(), "wrong-name", "mismatch bytes", Some(owner.path.as_path())).unwrap();
    std::fs::rename(dir.path.join("harness-wrong-name"), dir.path.join("harness-renamed")).unwrap();
    // A folder without agent file or marker, and folders of other programs.
    std::fs::create_dir_all(dir.path.join("harness-empty")).unwrap();
    std::fs::create_dir_all(dir.path.join("cc-delegate-work")).unwrap();
    std::fs::write(dir.path.join("cc-delegate-work/agent.md"), "keep me").unwrap();
    std::fs::create_dir_all(dir.path.join("other-agent")).unwrap();
    let sessions = std::collections::BTreeSet::from(["live".to_owned()]);
    assert_eq!(cleanup_owned_harness_agents(dir.path.as_path(), owner.path.as_path(), &sessions).unwrap(), 1);
    assert!(!dir.path.as_path().join("harness-orphan").exists());
    for sid in ["live", "foreign", "legacy", "malformed", "renamed"] {
        assert!(dir.path.as_path().join(format!("harness-{sid}/agent.md")).is_file());
    }
    assert!(dir.path.join("harness-empty").is_dir() && dir.path.join("other-agent").is_dir());
    assert!(dir.path.join("cc-delegate-work/agent.md").is_file());
    // Different services cannot cross-delete; restarts preserve existing sessions.
    assert_eq!(cleanup_owned_harness_agents(dir.path.as_path(), owner.path.as_path(), &sessions).unwrap(), 0);
    assert_eq!(
        cleanup_owned_harness_agents(
            dir.path.as_path(),
            foreign.path.as_path(),
            &std::collections::BTreeSet::from(["foreign".into()])
        )
        .unwrap(),
        0
    );
}

#[test]
fn mcp_registration_checks_existing_and_preserves_other_servers() {
    let tmp = TempDir::new("mcp_cfg");
    let cfg_path = tmp.path.join("mcp_config.json");
    let script_path = tmp.path.join("harness-tools.mjs");
    std::fs::write(&script_path, "// mock").unwrap();
    let abs = std::fs::canonicalize(&script_path).unwrap();
    let abs_norm = abs.to_string_lossy().replace('\\', "/");
    let abs_norm = abs_norm.strip_prefix("//?/").unwrap_or(&abs_norm).to_owned();

    // Missing config -> registers once
    let mut calls = 0usize;
    let added = ensure_harness_mcp_registered_with(&cfg_path, &script_path, |p| {
        calls += 1;
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "ptc": { "command": "node", "args": ["C:/ptc/server.mjs"], "disabled": false },
                    "harness": { "command": "node", "args": [p], "disabled": false }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert!(added);
    assert_eq!(calls, 1);

    // Already matching -> skips
    let added2 = ensure_harness_mcp_registered_with(&cfg_path, &script_path, |_| {
        calls += 1;
        Ok(())
    })
    .unwrap();
    assert!(!added2);
    assert_eq!(calls, 1);

    let cfg: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(cfg["mcpServers"]["ptc"]["args"][0], "C:/ptc/server.mjs");
    assert_eq!(
        cfg["mcpServers"]["harness"]["args"][0].as_str().unwrap().replace('\\', "/").to_ascii_lowercase(),
        abs_norm.to_ascii_lowercase()
    );
}

// ── Mock AgyCommandRunner for Steer/Cancel, Grace Period, Interrupted & 429 ──

struct ScriptedSpawn {
    lines: Vec<String>,
    delay_between_lines: Duration,
    hold_open_after_lines: bool,
    finish_tool_after: Option<(Duration, String)>,
    exit_code: Option<i32>,
    stderr: String,
}

impl ScriptedSpawn {
    /// Prints these lines and exits with this code.
    fn exits(lines: &[&str], exit_code: i32) -> Self {
        Self {
            lines: lines.iter().map(|line| line.to_string()).collect(),
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: false,
            finish_tool_after: None,
            exit_code: Some(exit_code),
            stderr: String::new(),
        }
    }

    /// Prints these lines and stays until it is killed.
    fn hangs(lines: &[&str]) -> Self {
        Self { hold_open_after_lines: true, ..Self::exits(lines, 0) }
    }
}

/// Something to do at the next such moment, once.
type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

fn run_hook(hook: &Hook) {
    let next = hook.lock().unwrap().take();
    if let Some(run) = next {
        run();
    }
}

#[derive(Clone)]
struct RecordedCall {
    env: Vec<(String, String)>,
    args: Vec<String>,
    stdin_payload: String,
}

struct MockRunner {
    /// How often the program was asked for its version: each time starts a process.
    versions_asked: AtomicUsize,
    usage_responses: Mutex<VecDeque<String>>,
    spawns: Mutex<VecDeque<ScriptedSpawn>>,
    recorded_calls: Mutex<Vec<RecordedCall>>,
    kill_count: Arc<AtomicUsize>,
    before_start: Hook,
    before_usage: Hook,
    before_kill: Arc<Hook>,
}

impl MockRunner {
    fn new() -> Self {
        Self {
            versions_asked: AtomicUsize::new(0),
            usage_responses: Mutex::new(VecDeque::new()),
            spawns: Mutex::new(VecDeque::new()),
            recorded_calls: Mutex::new(Vec::new()),
            kill_count: Arc::new(AtomicUsize::new(0)),
            before_start: Hook::default(),
            before_usage: Hook::default(),
            before_kill: Arc::default(),
        }
    }
}

impl AgyCommandRunner for MockRunner {
    fn version(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
        self.versions_asked.fetch_add(1, Ordering::SeqCst);
        Ok("1.5.9-mock".to_owned())
    }

    fn usage(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
        run_hook(&self.before_usage);
        Ok(self.usage_responses.lock().unwrap().pop_front().unwrap_or_else(|| read_fixture("w14p/usage.json")))
    }

    fn mcp_add(&self, _agy_bin: &Path, _script_path: &str) -> Result<(), ProviderError> {
        Ok(())
    }

    fn spawn_turn(
        &self,
        _agy_bin: &Path,
        args: &[String],
        _cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        self.recorded_calls.lock().unwrap().push(RecordedCall {
            env: env_vars.to_vec(),
            args: args.to_vec(),
            stdin_payload: stdin_payload.to_owned(),
        });
        run_hook(&self.before_start);
        let script = self.spawns.lock().unwrap().pop_front().expect("scripted spawn");

        let (tx, rx) = mpsc::unbounded_channel();
        let killed = Arc::new(AtomicBool::new(false));
        let killed_thread = Arc::clone(&killed);
        let kill_counter = Arc::clone(&self.kill_count);
        let before_kill = Arc::clone(&self.before_kill);

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let killed_wait = Arc::clone(&killed);
        let exit_code = script.exit_code;
        let stderr = script.stderr.clone();

        std::thread::spawn(move || {
            for line in script.lines {
                if killed_thread.load(Ordering::Acquire) {
                    break;
                }
                let _ = tx.send(line);
                if !script.delay_between_lines.is_zero() {
                    std::thread::sleep(script.delay_between_lines);
                }
            }
            if let Some((after, done_line)) = script.finish_tool_after {
                let start = Instant::now();
                while start.elapsed() < after {
                    if killed_thread.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !killed_thread.load(Ordering::Acquire) {
                    let _ = tx.send(done_line);
                }
            }
            if script.hold_open_after_lines {
                let start = Instant::now();
                while !killed_thread.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(60) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let _ = done_tx.send(());
        });

        let wait_handle = std::thread::spawn(move || {
            let _ = done_rx.recv();
            if killed_wait.load(Ordering::Acquire) {
                Some(1)
            } else {
                exit_code
            }
        });
        let stderr_handle = std::thread::spawn(move || stderr);

        Ok(SpawnedAgyTurn {
            pid: 99999,
            stdout_lines: rx,
            stderr_handle,
            wait_handle,
            kill_fn: Box::new(move |_pid| {
                run_hook(&before_kill);
                kill_counter.fetch_add(1, Ordering::SeqCst);
                killed.store(true, Ordering::Release);
            }),
        })
    }
}

/// A signed-out AGY opens the browser by itself: the first program of that name in PATH must do nothing during a turn.
/// This only looks it up and never runs it.
/// Signed out, AGY opens a browser by itself; in a turn the first opener it finds on PATH must do nothing. This only looks for it and never runs it.
#[tokio::test]
async fn a_turn_gives_agy_no_way_to_open_a_browser() {
    let tmp = TempDir::new("no-browser");
    let runner = Arc::new(MockRunner::new());
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: Some(tmp.path.join("agents")),
            auto_register_mcp: false,
            ..AgyBridgeConfig::default()
        },
        runner.clone(),
    );
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-browser","status":"SUCCESS","response":"ok"}}"#
                .into(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let mut stream = bridge
        .run_turn(
            "ses-browser",
            "run",
            "gemini-4-hydrogen-low",
            tmp.path.to_string_lossy().as_ref(),
            vec![],
            "go",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(event) = next_item(&mut stream).await {
        event.unwrap();
    }
    let env = runner.recorded_calls.lock().unwrap()[0].env.clone();
    let path = env
        .into_iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map_or_else(|| std::env::var("PATH").unwrap(), |(_, value)| value);
    let mut find = if cfg!(windows) {
        let mut find = harness_process::command("where");
        find.arg("rundll32");
        find
    } else {
        let mut find = harness_process::command("sh");
        find.args(["-c", if cfg!(target_os = "macos") { "command -v open" } else { "command -v xdg-open" }]);
        find
    };
    let found = String::from_utf8(find.env("PATH", path).output().unwrap().stdout).unwrap();
    let opener = std::fs::read_to_string(found.lines().next().unwrap()).unwrap();
    assert!(matches!(opener.as_str(), "" | "#!/bin/sh\n"), "{found}: {opener}");
}

/// An AGY without a login: it asks for one and waits a minute.
fn signed_out_agy(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    let (agy, script) = (dir.join("agy.cmd"), "@echo off\r\nif \"%~1\"==\"--version\" (echo 1.6.2& exit /b 0)\r\necho Authentication required. Please visit the URL to log in:>&2\r\nping -n 60 127.0.0.1 >nul\r\n");
    #[cfg(unix)]
    let (agy, script) = (dir.join("agy"), "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.6.2 && exit 0\necho 'Authentication required. Please visit the URL to log in:' >&2\nsleep 60\n");
    std::fs::write(&agy, script).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&agy, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    agy
}

/// The process kept between turns says so too, before its start times out.
#[tokio::test]
async fn a_signed_out_agy_does_not_keep_the_next_turn_waiting() {
    let tmp = TempDir::new("signed-out-resident");
    let agy = signed_out_agy(&tmp.path);
    let mut resident = SystemAgyCommandRunner.spawn_resident(&agy, &[], &tmp.path, &[]).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(20), resident.stdout.recv()).await;
    assert_eq!(ended, Ok(None), "still waiting for a sign-in");
}

/// No browser opens any more, so a missing sign-in must be reported at once instead of after the 60 s of AGY.
/// With no browser opening, being signed out must be reported at once, not after the 60 seconds AGY waits.
#[tokio::test]
async fn a_signed_out_agy_fails_the_turn_at_once() {
    let tmp = TempDir::new("signed-out");
    let agy = signed_out_agy(&tmp.path);
    let bridge = AgyBridge::new(AgyBridgeConfig {
        agy_bin: Some(agy),
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    });
    let mut stream = bridge
        .run_turn(
            "ses-signed-out",
            "run",
            "gemini-4-hydrogen-low",
            tmp.path.to_string_lossy().as_ref(),
            vec![],
            "go",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut last = None;
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = next_item(&mut stream).await {
            last = Some(event);
        }
    })
    .await;
    assert!(ended.is_ok(), "still waiting for a sign-in");
    assert!(matches!(last, Some(Err(ProviderError::AuthRequired { .. }))), "{last:?}");
}

#[tokio::test]
async fn agy_launch_refreshes_catalog_and_per_tool_permissions() {
    let tmp = TempDir::new("mcp-catalog");
    let runner = Arc::new(MockRunner::new());
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: Some(tmp.path.join("agents")),
            auto_register_mcp: false,
            ..AgyBridgeConfig::default()
        },
        runner.clone(),
    );
    let tool = "mcp__fake__echo";
    for (run, id) in [("first", Some("catalog-v1")), ("disabled", None), ("readonly", Some("readonly-v1"))] {
        let definitions = if run == "readonly" {
            harness_types::features::bridge_tool_definitions(true, true, false, true)
                .iter()
                .map(|t| json!({"name": t["name"], "description": t["description"], "inputSchema": t["parameters"]}))
                .collect()
        } else if id.is_some() {
            vec![json!({"name": tool})]
        } else {
            Vec::new()
        };
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![
                r#"{"event":"result","result":{"conversation_id":"conv-catalog","status":"SUCCESS","response":"ok"}}"#
                    .into(),
            ],
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: false,
            finish_tool_after: None,
            exit_code: Some(0),
            stderr: String::new(),
        });
        let mut stream = bridge
            .run_turn(
                "ses-catalog",
                run,
                "gemini-4-hydrogen-low",
                tmp.path.to_string_lossy().as_ref(),
                vec![],
                "go",
                Some(AgyMcpSessionEnv {
                    catalog_id: id.map(str::to_owned),
                    tool_definitions: definitions.into(),
                    ..Default::default()
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        while let Some(event) = next_item(&mut stream).await {
            event.unwrap();
        }
        let calls = runner.recorded_calls.lock().unwrap();
        let launch = calls.last().unwrap();
        assert_eq!(launch.env.iter().find(|(k, _)| k == "HARNESS_MCP_CATALOG").map(|(_, v)| v.as_str()), id);
        let settings: serde_json::Value = serde_json::from_str(launch.args.last().unwrap()).unwrap();
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        assert_eq!(allow.contains(&json!(format!("mcp(harness/{tool})"))), run == "first");
        if run == "readonly" {
            assert_eq!(
                allow,
                &["read", "grep", "glob", "report_blocker", "report_safety_block", "session_logs", "run_code"]
                    .iter()
                    .map(|name| json!(format!("mcp(harness/{name})")))
                    .collect::<Vec<_>>()
            );
            let md = std::fs::read_to_string(tmp.path.join("agents/harness-ses-catalog/agent.md")).unwrap();
            assert!(
                md.contains("  - `run_code(")
                    && md.lines().any(|line| line.starts_with("  - `run_code(")
                        && line.contains("code: string")
                        && line.contains("rationale?: string"))
            );
            assert!(md.contains("h.session_logs") && !md.contains("h.write"));
            assert!(!md.contains("  - `bash(") && !md.contains("  - `browser("));
        }
        assert!(!launch.args.iter().any(|a| a == "--dangerously-skip-permissions"));
    }
}

#[tokio::test]
async fn run_cancel_rejects_replaced_receiver_and_accepts_current_run() {
    let tmp = TempDir::new("run-cancel");
    let runner = Arc::new(MockRunner::new());
    for _ in 0..2 {
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![],
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: true,
            finish_tool_after: None,
            exit_code: Some(0),
            stderr: String::new(),
        });
    }
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            // Cancellation mocks must also isolate agents from the user directory.
            agents_dir: Some(tmp.path.join("agents")),
            auto_register_mcp: false,
            ..AgyBridgeConfig::default()
        },
        runner.clone(),
    );
    let cwd = tmp.path.to_string_lossy();
    let mut a = bridge
        .run_turn("s", "A", "gemini-4-hydrogen-low", cwd.as_ref(), vec![], "A", None, CancellationToken::new())
        .await
        .unwrap();
    assert!(!bridge.signal_run_cancel("other-session", "A"));
    assert!(!bridge.signal_run_cancel("s", "wrong-run"));
    assert!(bridge.signal_run_cancel("s", "A"));
    while next_item(&mut a).await.is_some() {}
    let mut b = bridge
        .run_turn("s", "B", "gemini-4-hydrogen-low", cwd.as_ref(), vec![], "B", None, CancellationToken::new())
        .await
        .unwrap();
    let kills = runner.kill_count.load(Ordering::SeqCst);
    assert!(!bridge.signal_run_cancel("s", "A"));
    assert!(!bridge.is_turn_cancelling("s"));
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), kills);
    assert!(bridge.signal_run_cancel("s", "B"));
    while next_item(&mut b).await.is_some() {}
    until(|| runner.kill_count.load(Ordering::SeqCst) > kills).await;
    assert!(!bridge.signal_run_cancel("s", "B"));
}

#[tokio::test]
async fn a_stop_gives_a_running_tool_its_grace_period_and_the_next_turn_says_so() {
    let tmp = TempDir::new("steer");
    let agents_dir = tmp.path.join("agents");
    let work_dir = tmp.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let runner = Arc::new(MockRunner::new());
    // Turn 1: active tool step ("bash"), stays open until killed after grace period
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":0,"state":"DONE","step_type":"user_input"}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"sleep 30"}}}}}"#.to_owned(),
        ],
        delay_between_lines: Duration::from_millis(10),
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    // Turn 2: resumed after interruption
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"resumed ok"}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":2,"cache_read_tokens":5,"total_tokens":15}}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-steer-1","status":"SUCCESS","response":"resumed ok"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(agents_dir.clone()),
        auto_register_mcp: false,
        tool_grace_period: Duration::from_millis(180),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());

    let cancel = CancellationToken::new();
    let mut s1 = bridge
        .run_turn(
            "ses-steer",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "run command",
            None,
            cancel.clone(),
        )
        .await
        .unwrap();

    // Wait until tool call arrives
    let mut saw_tool = false;
    while let Some(ev) = next_item(&mut s1).await {
        if matches!(ev, Ok(BackendEvent::Model(ModelEvent::ToolCall { name, .. })) if name == "bash") {
            saw_tool = true;
            break;
        }
    }
    assert!(saw_tool);

    // First cancel enters tool grace period (180ms); should NOT kill immediately
    let t_cancel = Instant::now();
    cancel.cancel();
    let mut saw_interrupted = false;
    let mut saw_cancelled = false;
    while let Some(ev) = next_item(&mut s1).await {
        match ev {
            Ok(BackendEvent::StateChanged { state }) if state == "interrupted" => {
                saw_interrupted = true;
            }
            Err(ProviderError::Cancelled) => {
                saw_cancelled = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_interrupted);
    assert!(saw_cancelled);
    assert!(t_cancel.elapsed() >= Duration::from_millis(140), "grace period bypassed");
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 1);

    // Turn 2 resumes with --conversation conv-steer-1 and interrupted prefix
    let mut s2 = bridge
        .run_turn(
            "ses-steer",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "continue safely",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut text2 = String::new();
    while let Some(ev) = next_item(&mut s2).await {
        if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) = ev {
            text2.push_str(&text);
        }
    }
    assert_eq!(text2, "resumed ok");

    {
        let calls = runner.recorded_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].args.windows(2).any(|w| w == ["--conversation", "conv-steer-1"]));
        let stdin_json: serde_json::Value = serde_json::from_str(calls[1].stdin_payload.trim()).unwrap();
        let sent = stdin_json["message"]["content"].as_str().unwrap();
        assert!(
            sent.starts_with("上一回合被用户中断，最后活跃工具为 bash，不要盲目重跑非幂等命令"),
            "unexpected resume prefix: {sent}"
        );
        assert!(sent.ends_with("continue safely"));
    }
}

#[tokio::test]
async fn handles_429_resource_exhausted_with_usage_refresh_and_backoff_or_rate_limited() {
    let tmp = TempDir::new("ratelimit");
    let work_dir = tmp.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    // Case 1: quota still > 0 -> backoff retry succeeds
    let runner = Arc::new(MockRunner::new());
    runner.usage_responses.lock().unwrap().push_back(read_fixture("w14p/usage.json"));
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-rl","status":"ERROR","error":"429 RESOURCE_EXHAUSTED: transient"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-rl","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"recovered"}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-rl","status":"SUCCESS","response":"recovered"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(20),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg.clone(), runner.clone());
    let mut s = bridge
        .run_turn(
            "ses-rl-1",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut got = String::new();
    while let Some(ev) = next_item(&mut s).await {
        if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) = ev {
            got.push_str(&text);
        }
    }
    assert_eq!(got, "recovered");

    // Case 2: bucket exhausted (remaining_fraction = 0.0) -> immediate RateLimited error with reset_time
    let exhausted_usage = serde_json::to_string(&json!({
        "command": {
            "name": "usage",
            "data": {
                "groups": [{
                    "name": "Gemini Models",
                    "buckets": [{
                        "id": "gemini-5h",
                        "name": "Five Hour Limit Remaining",
                        "window": "5h",
                        "remaining_fraction": 0.0,
                        "reset_time": "2026-11-16T05:00:00Z"
                    }]
                }]
            }
        }
    }))
    .unwrap();
    let runner2 = Arc::new(MockRunner::new());
    runner2.usage_responses.lock().unwrap().push_back(exhausted_usage);
    runner2.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-rl2","status":"ERROR","error":"RESOURCE_EXHAUSTED"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    let bridge2 = AgyBridge::with_runner(cfg, runner2);
    let mut s2 = bridge2
        .run_turn(
            "ses-rl-2",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut rl_err = None;
    while let Some(ev) = next_item(&mut s2).await {
        if let Err(e) = ev {
            rl_err = Some(e);
            break;
        }
    }
    match rl_err.expect("rate limited error") {
        ProviderError::RateLimited { message, .. } => {
            assert!(message.contains("agy:gemini"), "msg={message}");
            assert!(message.contains("2026-11-16T05:00:00Z"), "msg={message}");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn a_session_has_its_agent_file_until_it_is_closed_and_the_version_is_asked_once() {
    let tmp = TempDir::new("agent_file");
    let bin = tmp.path.join("agy.exe");
    std::fs::write(&bin, "one").unwrap();
    let agent = tmp.path.join("agents/harness-ses-open-1/agent.md");
    let runner = Arc::new(MockRunner::new());
    let cfg = AgyBridgeConfig {
        agy_bin: Some(bin.clone()),
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    // What the turn answers does not matter here: the agent file and the version come before it.
    let turn = async || {
        let folder = tmp.path.to_string_lossy().into_owned();
        let layers = vec!["Follow strict rules.".to_owned()];
        let model = "gemini-4-hydrogen-low";
        let started = bridge.run_turn("ses-open-1", "run", model, folder, layers, "hi", None, CancellationToken::new());
        if let Ok(mut stream) = started.await {
            while next_item(&mut stream).await.is_some() {}
        }
        runner.versions_asked.load(Ordering::SeqCst)
    };
    assert_eq!(turn().await, 1);
    assert!(std::fs::read_to_string(&agent).unwrap().contains("Follow strict rules."));
    assert_eq!(turn().await, 1, "asking again would start a process before every turn");
    std::fs::File::options().write(true).open(&bin).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(turn().await, 2, "an update has replaced the program");
    bridge.close_session("ses-open-1");
    assert!(!agent.parent().unwrap().exists());
}

// Usage totals, replay after a rate limit, resume after a restart, cleanup at exit

#[test]
fn multi_step_turn_keeps_result_usage_summary() {
    // A recorded turn: an agent_response before and after one tool call, and the totals of the turn in the result.
    let raw = read_fixture("w14d/q4-mcp-skip.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut usages = Vec::new();
    let mut partials = Vec::new();
    let mut snapshots = Vec::new();
    let mut cache_requests = Vec::new();
    for line in raw.lines() {
        for ev in parser.feed_line(line) {
            match ev {
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => usages.push(usage),
                Ok(BackendEvent::Model(ModelEvent::PartialUsage { usage })) => partials.push(usage),
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => {
                    snapshots.push(input_tokens);
                }
                Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                    cache_requests.push((cache_read_tokens, cache_write_tokens))
                }
                _ => {}
            }
        }
    }
    assert_eq!(snapshots, vec![798, 1049], "per-step ContextSnapshot must reflect single-request input");
    assert_eq!(cache_requests, vec![(0, 0), (0, 0)]);
    assert_eq!(partials.len(), 2, "expected 2 cumulative PartialUsage checkpoints");
    assert_eq!(partials[0].input_tokens, 798);
    assert_eq!(partials[1].input_tokens, 1847);
    assert_eq!(usages.len(), 1, "only terminal result emits final ModelEvent::Usage");
    let last = &usages[0];
    assert_eq!(
        (last.input_tokens, last.output_tokens, last.reasoning_tokens),
        (1847, 185, Some(85)),
        "final usage must be the result summary"
    );
}

#[test]
fn multi_step_agy_turn_separates_context_snapshot_from_cumulative_result_usage() {
    let mut parser = AgyStreamParser::new("gemini-4-neon-high", "1.5.15", None);
    let lines = [
        json!({"event":"init","conversation_id":"conv-run5"}).to_string(),
        json!({"event":"step_update","step_update":{
            "conversation_id":"conv-run5","step_index":1,"step_type":"agent_response","state":"DONE",
            "usage":{"input_tokens":17427,"cache_read_tokens":0,"output_tokens":500}
        }})
        .to_string(),
        json!({"event":"step_update","step_update":{
            "conversation_id":"conv-run5","step_index":3,"step_type":"agent_response","state":"DONE",
            "usage":{"input_tokens":9500,"cache_read_tokens":108331,"output_tokens":800}
        }})
        .to_string(),
        json!({"event":"result","result":{
            "conversation_id":"conv-run5","status":"SUCCESS","response":"done",
            "usage":{"input_tokens":121915,"cache_read_tokens":994979,"output_tokens":26748}
        }})
        .to_string(),
    ];
    let mut snapshots = Vec::new();
    let mut final_usages = Vec::new();
    for line in &lines {
        for ev in parser.feed_line(line) {
            match ev {
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => snapshots.push(input_tokens),
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => final_usages.push(usage),
                _ => {}
            }
        }
    }
    assert_eq!(snapshots, vec![17_427, 117_831]);
    assert_eq!(final_usages.len(), 1);
    assert_eq!(final_usages[0].input_tokens, 121_915);
    assert_eq!(final_usages[0].cache_read_tokens, 994_979);
}

#[tokio::test]
async fn rate_limit_after_tool_step_does_not_replay_the_original_task() {
    let tmp = TempDir::new("rl_tool");
    let work_dir = tmp.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let runner = Arc::new(MockRunner::new());
    // Turn 1: the tool ran, then the next model call gets a 429.
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-side-effect","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"echo hi >> counter.txt"}}}}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-side-effect","step_index":1,"state":"DONE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"echo hi >> counter.txt"}},"output":"hi"}}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"ERROR","error":"429 RESOURCE_EXHAUSTED: transient"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    // The trap: an automatic retry would use up this script and "succeed".
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"SUCCESS","response":"REPLAYED"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    // Turn 2 continues.
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"SUCCESS","response":"continued"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(5),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let mut s1 = bridge
        .run_turn(
            "ses-rl-tool",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "append a line then report",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut err = None;
    let mut replayed = false;
    while let Some(ev) = next_item(&mut s1).await {
        match ev {
            Err(e) => {
                err = Some(e);
                break;
            }
            Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "REPLAYED" => {
                replayed = true;
            }
            _ => {}
        }
    }
    assert!(!replayed, "original task was replayed after a side effect");
    match err.expect("rate limited error") {
        ProviderError::RateLimited { message, .. } => {
            assert!(message.contains("未自动重放"), "msg={message}");
            assert!(message.contains("bash"), "msg={message}");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "the original task must not be submitted twice");
    let (interrupted, last_tool) = bridge.session_interrupted_info("ses-rl-tool");
    assert!(interrupted, "turn with side effects must be marked interrupted");
    assert_eq!(last_tool.as_deref(), Some("bash"));

    // The next turn goes on with the prefix for interrupted turns instead of replaying the task.
    let mut s2 = bridge
        .run_turn(
            "ses-rl-tool",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "continue safely",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while next_item(&mut s2).await.is_some() {}
    {
        let calls = runner.recorded_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let stdin_json: serde_json::Value = serde_json::from_str(calls[1].stdin_payload.trim()).unwrap();
        let sent = stdin_json["message"]["content"].as_str().unwrap();
        assert!(sent.starts_with("上一回合被用户中断，最后活跃工具为 bash"), "unexpected resume prefix: {sent}");
    }
}

#[tokio::test]
async fn restored_conversation_ref_is_used_after_restart() {
    let tmp = TempDir::new("restore_conv");
    let work_dir = tmp.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };

    let runner1 = Arc::new(MockRunner::new());
    runner1.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-restart-1"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-restart-1","status":"SUCCESS","response":"hi","usage":{"input_tokens":10,"output_tokens":2,"thinking_tokens":1}}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge1 = AgyBridge::with_runner(cfg.clone(), runner1);
    let mut s1 = bridge1
        .run_turn(
            "ses-restore",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut captured = Vec::new();
    while let Some(ev) = next_item(&mut s1).await {
        if let Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) = ev {
            captured.push(backend_checkpoint_ref);
        }
    }
    assert_eq!(captured, vec!["conv-restart-1".to_owned()]);
    assert_eq!(bridge1.session_conversation_id("ses-restore").as_deref(), Some("conv-restart-1"));

    // A restarted process: the new bridge knows no session and only has the stored reference.
    let runner2 = Arc::new(MockRunner::new());
    runner2.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-restart-1"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-restart-1","status":"SUCCESS","response":"resumed"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge2 = AgyBridge::with_runner(cfg, runner2.clone());
    assert_eq!(bridge2.session_conversation_id("ses-restore"), None);
    assert!(bridge2.restore_conversation("ses-restore", &captured[0]));
    let mut s2 = bridge2
        .run_turn(
            "ses-restore",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "follow up",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while next_item(&mut s2).await.is_some() {}
    let calls = runner2.recorded_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].args.windows(2).any(|w| w == ["--conversation", "conv-restart-1"]),
        "restored conversation id missing from argv: {:?}",
        calls[0].args
    );
}

#[cfg(windows)]
#[tokio::test]
async fn shutdown_kills_live_child_processes() {
    struct LongRunningRunner;

    impl AgyCommandRunner for LongRunningRunner {
        fn version(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
            Ok("1.5.9-long".to_owned())
        }
        fn usage(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
            Ok(read_fixture("w14p/usage.json"))
        }
        fn mcp_add(&self, _agy_bin: &Path, _script_path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _agy_bin: &Path,
            _args: &[String],
            cwd: &Path,
            stdin_payload: &str,
            env_vars: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            // A real child that runs for long: the cleanup must kill it with everything below it.
            SystemAgyCommandRunner.spawn_turn(
                Path::new("ping.exe"),
                &["-n".to_owned(), "120".to_owned(), "127.0.0.1".to_owned()],
                cwd,
                stdin_payload,
                env_vars,
            )
        }
    }

    let tmp = TempDir::new("shutdown");
    let work_dir = tmp.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.path.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, Arc::new(LongRunningRunner));
    let _stream = bridge
        .run_turn(
            "ses-shutdown",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "long task",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = loop {
        let pids = bridge.live_child_pids();
        if !pids.is_empty() {
            break pids;
        }
        assert!(Instant::now() < deadline, "agy child never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(pids.iter().any(|p| harness_tools::is_process_alive(*p)));

    bridge.shutdown(Duration::from_secs(5)).await;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if pids.iter().all(|p| !harness_tools::is_process_alive(*p)) {
            break;
        }
        assert!(Instant::now() < deadline, "child process still alive after shutdown: {pids:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(bridge.live_child_pids().is_empty());
    assert!(!bridge.has_active_turn("ses-shutdown"));
}

/// A new turn waits until the tool of the previous one had its grace period. Stop has to end that wait too.
#[tokio::test]
async fn a_turn_that_waits_for_the_previous_one_can_be_cancelled() {
    let tmp = TempDir::new("cancel-wait");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![r#"{"event":"step_update","step_update":{"conversation_id":"conv-wait","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"sleep 90"}}}}}"#.to_owned()],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let config = AgyBridgeConfig {
        agents_dir: None,
        auto_register_mcp: false,
        tool_grace_period: Duration::from_secs(90),
        ..Default::default()
    };
    let bridge = AgyBridge::with_runner(config, runner);
    let workspace = tmp.path.to_string_lossy();
    let turn = |run, cancel| {
        bridge.run_turn("wait", run, "gemini-4-hydrogen-low", workspace.as_ref(), vec![], "hello", None, cancel)
    };
    let mut first = turn("run1", CancellationToken::new()).await.unwrap();
    while !matches!(next_item(&mut first).await.unwrap(), Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))) {}

    let stop = CancellationToken::new();
    let stop_once_it_waits = async {
        while !bridge.is_turn_cancelling("wait") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.cancel();
    };
    let both = async { tokio::join!(turn("run2", stop.clone()), stop_once_it_waits).0 };
    let second = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the wait ignored the cancellation");
    assert!(matches!(second.err(), Some(ProviderError::Cancelled)));
    assert!(bridge.has_active_turn("wait"), "the second turn waited for the first one to end");
}

#[tokio::test]
async fn silent_agy_deadline_kills_child_and_allows_next_turn() {
    let tmp = TempDir::new("deadline");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_millis(30),
            turn_timeout: Duration::from_secs(1),
            ..Default::default()
        },
        runner.clone(),
    );
    let (mcp, child_tools, turn_tools) = mcp_with_tool_tokens();
    let mut stream = bridge
        .run_turn(
            "deadline",
            "run1",
            "gemini-4-hydrogen-medium",
            tmp.path.to_string_lossy().as_ref(),
            vec![],
            "hello",
            Some(mcp),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!child_tools.is_cancelled() && !turn_tools.lock().unwrap().is_cancelled());
    let error = tokio::time::timeout(Duration::from_secs(30), std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)))
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("AGY_TIMEOUT"));
    while std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.is_some() {}
    assert!(runner.kill_count.load(Ordering::SeqCst) > 0);
    assert!(!bridge.has_active_turn("deadline"));
    assert!(child_tools.is_cancelled() && turn_tools.lock().unwrap().is_cancelled(), "nobody waits for their answers");
}

/// An environment with both ways to stop the tools of a turn: the token of a subagent and the one the bridge hands out.
fn mcp_with_tool_tokens() -> (AgyMcpSessionEnv, CancellationToken, Arc<Mutex<CancellationToken>>) {
    let (child_tools, turn_tools) = (CancellationToken::new(), Arc::new(Mutex::new(CancellationToken::new())));
    let handed_out = Arc::clone(&turn_tools);
    let mcp = AgyMcpSessionEnv {
        tool_cancel: Some(child_tools.clone()),
        on_turn_tool_cancel: Some(Arc::new(move |cancel| *handed_out.lock().unwrap() = cancel)),
        ..Default::default()
    };
    (mcp, child_tools, turn_tools)
}

/// Waits until the turn is over and returns everything it said.
async fn rest<S: Stream + Unpin>(stream: &mut S) -> Vec<S::Item> {
    let mut items = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(item) = next_item(stream).await {
            items.push(item);
        }
    })
    .await
    .expect("the turn does not end");
    items
}

async fn until(what: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing happened");
}

fn bridge_in(tmp: &TempDir, runner: &Arc<MockRunner>, config: AgyBridgeConfig) -> AgyBridge {
    let config = AgyBridgeConfig { agents_dir: Some(tmp.path.join("agents")), auto_register_mcp: false, ..config };
    AgyBridge::with_runner(config, runner.clone())
}

async fn start(
    bridge: &AgyBridge,
    tmp: &TempDir,
    mcp: Option<AgyMcpSessionEnv>,
    cancel: &CancellationToken,
) -> harness_providers::BackendStream {
    let cwd = tmp.path.to_string_lossy().into_owned();
    bridge.run_turn("s", "run", "gemini-4-hydrogen-low", cwd, vec![], "go", mcp, cancel.clone()).await.unwrap()
}

/// A tool step that asks for a rate limited page is not a rate limit of the model.
const TOOL_RUNS: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"bash"}}"#;
const TOOL_WAS_RATE_LIMITED: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"ERROR","step_type":"tool","tool_name":"bash","tool_info":{"error":{"message":"HTTP 429 Too Many Requests"}}}}"#;
const RATE_LIMITED: &str =
    r#"{"event":"result","result":{"conversation_id":"c","status":"ERROR","error":"429 RESOURCE_EXHAUSTED"}}"#;

const TOOL_IS_DONE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"tool","tool_name":"bash"}}"#;
const ANSWERED: &str =
    r#"{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"This is the answer."}}"#;

fn is_tool_call(event: &Option<Result<BackendEvent, ProviderError>>) -> bool {
    matches!(event, Some(Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))))
}

/// Killed halfway, a tool could leave half a file behind.
#[tokio::test]
async fn a_stop_waits_for_the_running_tool_and_for_nothing_after_it() {
    let tmp = TempDir::new("grace");
    let runner = Arc::new(MockRunner::new());
    let tool_time = Duration::from_millis(200);
    let script = ScriptedSpawn {
        finish_tool_after: Some((tool_time, TOOL_IS_DONE.to_owned())),
        ..ScriptedSpawn::hangs(&[TOOL_RUNS])
    };
    runner.spawns.lock().unwrap().push_back(script);
    let config = AgyBridgeConfig { tool_grace_period: Duration::from_secs(600), ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let started = Instant::now();
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    while !is_tool_call(&next_item(&mut stream).await) {}
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(started.elapsed() >= tool_time, "the tool was still running");
}

#[tokio::test]
async fn a_second_stop_does_not_wait_for_the_running_tool() {
    let tmp = TempDir::new("second-stop");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[TOOL_RUNS]));
    let config = AgyBridgeConfig { tool_grace_period: Duration::from_secs(600), ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let (mcp, _, turn_tools) = mcp_with_tool_tokens();
    let told_first = Arc::new(AtomicBool::new(false));
    let (tools, told) = (Arc::clone(&turn_tools), Arc::clone(&told_first));
    let look = move || told.store(tools.lock().unwrap().is_cancelled(), Ordering::SeqCst);
    *runner.before_kill.lock().unwrap() = Some(Box::new(look));
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    while !is_tool_call(&next_item(&mut stream).await) {}
    assert!(bridge.signal_session_cancel("s"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0, "after one stop the tool may finish");
    assert!(!turn_tools.lock().unwrap().is_cancelled());
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(told_first.load(Ordering::SeqCst), "the tool stops before its caller is killed, not after its end");
}

/// Killing a process can take long under load. The next turn does not wait for that forever.
#[tokio::test]
async fn the_late_end_of_a_turn_leaves_the_next_one_alone() {
    let tmp = TempDir::new("late-end");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::hangs(&[]), ScriptedSpawn::hangs(&[])]);
    let (kill_now, gate) = std::sync::mpsc::channel();
    *runner.before_kill.lock().unwrap() = Some(Box::new(move || gate.recv().unwrap()));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { tool_grace_period: Duration::ZERO, ..Default::default() });
    let mut first = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    until(|| !bridge.live_child_pids().is_empty()).await;
    let (cwd, model) = (tmp.path.to_string_lossy().into_owned(), "gemini-4-hydrogen-low");
    let second = bridge.run_turn("s", "run-2", model, cwd, vec![], "go on", None, CancellationToken::new());
    let mut second = second.await.unwrap();
    kill_now.send(()).unwrap();
    assert!(matches!(rest(&mut first).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(bridge.signal_run_cancel("s", "run-2"), "the bridge still knows the second turn");
    assert!(matches!(rest(&mut second).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(!bridge.has_active_turn("s"));
}

#[tokio::test]
async fn a_stop_does_not_wait_for_the_quota() {
    for by_token in [false, true] {
        let tmp = TempDir::new("stop-quota");
        let runner = Arc::new(MockRunner::new());
        runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
        let (answer_now, gate) = std::sync::mpsc::channel::<()>();
        *runner.before_usage.lock().unwrap() = Some(Box::new(move || {
            let _ = gate.recv();
        }));
        let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { rate_limit_max_retries: 2, ..Default::default() });
        let cancel = CancellationToken::new();
        let mut stream = start(&bridge, &tmp, None, &cancel).await;
        until(|| runner.before_usage.lock().unwrap().is_none()).await;
        if by_token {
            cancel.cancel();
        } else {
            assert!(bridge.signal_session_cancel("s"));
        }
        assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))), "by token: {by_token}");
        assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
        drop(answer_now);
    }
}

#[tokio::test]
async fn a_stop_ends_the_wait_before_the_next_try() {
    let tmp = TempDir::new("stop-backoff");
    let runner = Arc::new(MockRunner::new());
    runner.usage_responses.lock().unwrap().push_back(read_fixture("w14p/usage.json"));
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
    let backoff = Duration::from_secs(600);
    let config =
        AgyBridgeConfig { rate_limit_max_retries: 2, rate_limit_initial_backoff: backoff, ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    // The quota is asked right before the wait.
    until(|| runner.usage_responses.lock().unwrap().is_empty()).await;
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_slow_start_and_the_late_process_is_killed() {
    for by_token in [false, true] {
        let tmp = TempDir::new("stop-start");
        let runner = Arc::new(MockRunner::new());
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[]));
        let (start_now, gate) = std::sync::mpsc::channel();
        *runner.before_start.lock().unwrap() = Some(Box::new(move || gate.recv().unwrap()));
        let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
        let cancel = CancellationToken::new();
        let mut stream = start(&bridge, &tmp, None, &cancel).await;
        until(|| !runner.recorded_calls.lock().unwrap().is_empty()).await;
        if by_token {
            cancel.cancel();
        } else {
            assert!(bridge.signal_run_cancel("s", "run"));
        }
        assert!(matches!(rest(&mut stream).await[..], [Err(ProviderError::Cancelled)]), "by token: {by_token}");
        assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
        start_now.send(()).unwrap();
        until(|| runner.kill_count.load(Ordering::SeqCst) == 1).await;
    }
}

#[tokio::test]
async fn a_stopped_turn_does_not_report_the_rate_limit_of_a_tool() {
    let tmp = TempDir::new("tool-429");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED]));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let cancel = CancellationToken::new();
    let mut stream = start(&bridge, &tmp, None, &cancel).await;
    while !matches!(next_item(&mut stream).await, Some(Ok(BackendEvent::Model(ModelEvent::ToolCall { .. })))) {}
    // The line that ends the tool brings no event of its own: wait until nothing runs any more.
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    let events = rest(&mut stream).await;
    assert!(
        matches!(&events[..], [Ok(BackendEvent::StateChanged { state }), Err(ProviderError::Cancelled)] if state == "interrupted"),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_rate_limited_tool_does_not_spoil_a_turn_that_ends_well() {
    let tmp = TempDir::new("tool-429-success");
    let runner = Arc::new(MockRunner::new());
    let script = ScriptedSpawn::exits(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED, ANSWERED], 0);
    runner.spawns.lock().unwrap().push_back(script);
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
}

/// The stream does not show every tool that ran on the host. Another try would repeat what it did.
#[tokio::test]
async fn a_tool_that_only_the_host_saw_rules_out_another_try() {
    let tmp = TempDir::new("host-tool-429");
    let runner = Arc::new(MockRunner::new());
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
    let config = AgyBridgeConfig {
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(1),
        ..Default::default()
    };
    let bridge = bridge_in(&tmp, &runner, config);
    let mcp = AgyMcpSessionEnv::default();
    let tools = mcp.tool_activity.clone();
    *runner.before_start.lock().unwrap() = Some(Box::new(move || drop(tools.start())));
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(
        matches!(error, ProviderError::RateLimited { message, .. } if message.contains("未自动重放原任务")),
        "{error:?}"
    );
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
}

/// Only the transcript holds the thinking, and it is read in the background.
#[tokio::test]
async fn the_thinking_of_a_turn_comes_before_its_end_and_only_once() {
    let tmp = TempDir::new("thinking");
    let brain = tmp.path.join("brain");
    let runner = Arc::new(MockRunner::new());
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { brain_dir: Some(brain.clone()), ..Default::default() });
    let init = r#"{"event":"init","conversation_id":"c"}"#;
    // The end comes before a look at the transcript, during one, and with the exit.
    let during =
        ScriptedSpawn { delay_between_lines: Duration::from_millis(5), ..ScriptedSpawn::exits(&[init, ANSWERED], 0) };
    let turns = [
        ("a new conversation", ScriptedSpawn::exits(&[init, ANSWERED], 0)),
        ("a resumed one", during),
        ("a crash", ScriptedSpawn::exits(&[], 2)),
    ];
    for (step, (thought, script)) in turns.into_iter().enumerate() {
        runner.spawns.lock().unwrap().push_back(script);
        let transcript = transcript_file_path(&brain, "c");
        *runner.before_start.lock().unwrap() = Some(Box::new(move || {
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(transcript).unwrap();
            // So long that it takes a while to read.
            let page = json!({"step_index": 2 * step, "type": "TOOL_RESULT", "content": "x".repeat(4_000_000)});
            let answer = json!({"step_index": 2 * step + 1, "type": "PLANNER_RESPONSE", "thinking": thought});
            std::io::Write::write_all(&mut file, format!("{page}\n{answer}\n").as_bytes()).unwrap();
        }));
        let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
        let events = rest(&mut stream).await;
        let thoughts = Vec::from_iter(events.iter().filter_map(|event| match event {
            Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text.as_str()),
            _ => None,
        }));
        assert_eq!(thoughts, [thought]);
        let end = events.last().unwrap();
        assert!(matches!(end, Err(_) | Ok(BackendEvent::Model(ModelEvent::Finished { .. }))), "{thought}: {end:?}");
    }
}

#[tokio::test]
async fn a_crash_after_the_model_went_on_is_not_the_rate_limit_of_a_tool() {
    let tmp = TempDir::new("tool-429-crash");
    let runner = Arc::new(MockRunner::new());
    let goes_on = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"I try something else"}}"#;
    let crash = |lines: &[&str]| ScriptedSpawn { stderr: "panic: boom".into(), ..ScriptedSpawn::exits(lines, 2) };
    runner.spawns.lock().unwrap().push_back(crash(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED, goes_on]));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let (mcp, _, turn_tools) = mcp_with_tool_tokens();
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(matches!(error, ProviderError::Protocol { message } if message.contains("panic: boom")), "{error:?}");
    assert!(turn_tools.lock().unwrap().is_cancelled(), "a tool that still runs has nobody to answer to");

    // Without a sign of life from the model, the rate limit is the likely reason.
    runner.spawns.lock().unwrap().push_back(crash(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED]));
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(
        matches!(error, ProviderError::RateLimited { message, .. } if message.contains("最后活跃工具 bash")),
        "{error:?}"
    );
}

#[tokio::test]
async fn agy_silent_host_tool_pauses_idle_but_not_cancellation() {
    for abort in [false, true] {
        let tmp = TempDir::new("silent-tool");
        let runner = Arc::new(MockRunner::new());
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![],
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: true,
            finish_tool_after: None,
            exit_code: Some(0),
            stderr: String::new(),
        });
        let idle = Duration::from_millis(250);
        let bridge = AgyBridge::with_runner(
            AgyBridgeConfig {
                agents_dir: None,
                auto_register_mcp: false,
                idle_timeout: idle,
                turn_timeout: Duration::from_secs(5),
                ..Default::default()
            },
            runner.clone(),
        );
        let activity = harness_providers::tool_activity::ToolActivity::default();
        let mut guard = Some(activity.start());
        let cancel = CancellationToken::new();
        let mut stream = bridge
            .run_turn(
                "silent-tool",
                "run",
                "gemini-4-hydrogen-medium",
                tmp.path.to_string_lossy().as_ref(),
                vec![],
                "go",
                Some(AgyMcpSessionEnv { tool_activity: activity, ..Default::default() }),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(tokio::time::timeout(idle * 2, next_item(&mut stream)).await.is_err());
        assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
        if abort {
            cancel.cancel();
        } else {
            drop(guard.take());
            assert!(tokio::time::timeout(idle / 2, next_item(&mut stream)).await.is_err());
        }
        let err = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(item) = next_item(&mut stream).await {
                match item {
                    Ok(BackendEvent::StateChanged { .. }) => continue,
                    Err(error) => return error,
                    other => panic!("unexpected result while waiting for termination: {other:?}"),
                }
            }
            panic!("stream closed without a terminal error");
        })
        .await
        .unwrap();
        if abort {
            assert!(matches!(err, ProviderError::Cancelled));
        } else {
            assert!(err.to_string().contains("AGY_TIMEOUT"));
        }
        assert!(runner.kill_count.load(Ordering::SeqCst) > 0);
    }
}

#[tokio::test]
async fn active_agy_turn_outlives_the_original_turn_deadline() {
    let tmp = TempDir::new("active-deadline");
    let runner = Arc::new(MockRunner::new());
    let progress = r#"{"event":"step_update","step_update":{"conversation_id":"active","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"progress "}}"#;
    // Together the lines last longer than the deadline. A pause between two of them never does, even on a busy machine.
    let mut lines = vec![progress.to_owned(); 45];
    lines.push(
        r#"{"event":"result","result":{"conversation_id":"active","status":"SUCCESS","response":"done"}}"#.to_owned(),
    );
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines,
        delay_between_lines: Duration::from_millis(50),
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_secs(10),
            turn_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        runner.clone(),
    );
    let mut stream = bridge
        .run_turn(
            "active-deadline",
            "run1",
            "gemini-4-hydrogen-medium",
            tmp.path.to_string_lossy().as_ref(),
            vec![],
            "long task",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        let mut finished = false;
        while let Some(item) = next_item(&mut stream).await {
            finished |= matches!(item.unwrap(), BackendEvent::Model(ModelEvent::Finished { .. }));
        }
        finished
    })
    .await
    .unwrap();
    assert!(finished);
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn initialization_wait_is_bounded_without_blocking_tokio() {
    struct SlowVersion;
    impl AgyCommandRunner for SlowVersion {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            std::thread::sleep(Duration::from_secs(2));
            Ok("slow".into())
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            unreachable!()
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            unreachable!()
        }
    }
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            startup_timeout: Duration::from_millis(20),
            ..Default::default()
        },
        Arc::new(SlowVersion),
    );
    let started = Instant::now();
    let result = bridge
        .run_turn("slow", "r", "gemini-4-hydrogen-medium", ".", vec![], "hello", None, CancellationToken::new())
        .await;
    assert!(result.err().unwrap().to_string().contains("initialization deadline"));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn d4_agy_history_restore_stable_after_soft_reject_and_hint() {
    let lines = vec![
        json!({"event": "init", "conversation_id": "conv-d4-restore-1"}).to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 1,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_code",
                "tool_info": {"parameters": {"code": "await h.write('x.txt', '1')"}}
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_code",
                "tool_info": {
                    "output": json!({
                        "status": "behavior_soft_reject",
                        "code": "BEHAVIOR_SOFT_REJECT",
                        "rule": "high_context_stall"
                    }).to_string()
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 2,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_code",
                "tool_info": {"parameters": {"code": "return await h.read('a.txt')"}}
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 2,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_code",
                "tool_info": {
                    "output": json!({
                        "ok": true,
                        "value": {"lines": 1},
                        "_harness_hint": {"rule": "micro_hint_only", "phase": "warned"}
                    }).to_string()
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 3,
                "step_type": "agent_response",
                "state": "DONE",
                "text_delta": "done"
            }
        })
        .to_string(),
        json!({
            "event": "result",
            "result": {"conversation_id": "conv-d4-restore-1", "status": "SUCCESS", "response": "done"}
        })
        .to_string(),
    ];

    let replay = |raw_lines: &[String]| {
        let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
        let mut events = Vec::new();
        for line in raw_lines {
            events.extend(parser.feed_line(line).into_iter().map(|r| format!("{r:?}")));
        }
        (events, parser.active_tool.clone(), parser.had_tool_step, parser.conversation_id.clone())
    };

    let (ev1, active1, had1, conv1) = replay(&lines);
    let (ev2, active2, had2, conv2) = replay(&lines);
    assert_eq!(ev1, ev2, "reloaded AGY history events must be identical");
    assert_eq!(active1, None, "all AGY tool steps must be closed");
    assert_eq!(active2, None);
    assert!(had1 && had2);
    assert_eq!(conv1, conv2);

    let mut p_check = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let tool_calls: Vec<String> = lines
        .iter()
        .flat_map(|l| p_check.feed_line(l))
        .filter_map(|ev| match ev {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, .. })) => Some(call_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls, vec!["conv-d4-restore-1:1".to_owned(), "conv-d4-restore-1:2".to_owned()]);
}
