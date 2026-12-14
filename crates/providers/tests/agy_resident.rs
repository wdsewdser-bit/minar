//! Fixture and mock unit tests for AGY background resident interactive mode.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_core::Stream;
use harness_providers::agy_bridge::{
    build_interactive_argv, confirm_model_switch_in_log, detect_resume_fork,
    ensure_trusted_workspace, evaluate_interactive_turn, expected_agy_backend_label,
    is_agy_resume_ready, match_new_conversation, read_transcript_steps, transcript_file_path, AgyBridge, AgyBridgeConfig,
    AgyCommandRunner, AgyStreamParser, AgyTurnOptions, InteractiveTurnVerdict,
    ResidentStdin, SpawnedAgyResident, SpawnedAgyTurn,
};
use harness_types::{BackendEvent, CallId, ModelEvent, ProviderError, QuotaBucketId};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "harness-agy-resident-test-{prefix}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../bridge/agy/fixtures")
        .join(rel)
}

async fn collect_stream(
    mut stream: harness_providers::BackendStream,
) -> Vec<Result<BackendEvent, ProviderError>> {
    struct Next<'a, S: ?Sized>(&'a mut S);
    impl<S: Stream + Unpin + ?Sized> std::future::Future for Next<'_, S> {
        type Output = Option<S::Item>;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            std::pin::Pin::new(&mut *self.0).poll_next(cx)
        }
    }
    let mut out = Vec::new();
    while let Some(item) = Next(&mut stream).await {
        out.push(item);
    }
    out
}

fn write_transcript_lines(brain_dir: &Path, conv_id: &str, lines: &[Value]) {
    let file = transcript_file_path(brain_dir, conv_id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut raw = String::new();
    for v in lines {
        raw.push_str(&serde_json::to_string(v).unwrap());
        raw.push('\n');
    }
    std::fs::write(&file, raw).unwrap();
}

fn append_transcript_line(brain_dir: &Path, conv_id: &str, line: &Value) {
    use std::io::Write;
    let file = transcript_file_path(brain_dir, conv_id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .unwrap();
    writeln!(f, "{}", serde_json::to_string(line).unwrap()).unwrap();
}

#[test]
fn transcript_fixture_converts_to_provider_events_via_shared_parser() {
    let raw = std::fs::read_to_string(fixture_path("sanitized/resident-interactive-turn.jsonl"))
        .expect("read fixture");
    let steps: Vec<Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.15", None);
    let mut events = Vec::new();
    let conv_id = "conv-fixture-01";
    for step in &steps[1..] {
        events.extend(parser.feed_transcript_step(Some(conv_id), step));
    }
    events.extend(parser.finish_transcript_turn(Some(conv_id), Some("OK: 42")));

    let ok_events: Vec<BackendEvent> = events.into_iter().map(|r| r.expect("ok event")).collect();

    assert!(ok_events.contains(&BackendEvent::CheckpointCaptured {
        backend_checkpoint_ref: conv_id.to_owned()
    }));
    assert_eq!(
        ok_events
            .iter()
            .filter(|e| matches!(e, BackendEvent::CheckpointCaptured { .. }))
            .count(),
        1,
        "CheckpointCaptured must be emitted exactly once"
    );

    let reasonings: Vec<&str> = ok_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::Model(ModelEvent::ReasoningDelta { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasonings,
        vec![
            "First inspect src/lib.rs via run_code.",
            "Tool returned 42, now answer."
        ]
    );

    let tool_calls: Vec<(&CallId, &str, &Value)> = ok_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::Model(ModelEvent::ToolCall {
                call_id,
                name,
                input,
            }) => Some((call_id, name.as_str(), input)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].0.as_str(), "conv-fixture-01:1");
    assert_eq!(tool_calls[0].1, "run_code");
    assert_eq!(tool_calls[0].2["code"], "return 42;");
    assert!(parser.had_tool_step);
    assert_eq!(parser.last_active_tool.as_deref(), Some("run_code"));

    let texts: String = ok_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::Model(ModelEvent::TextDelta { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, "OK: 42");

    let usages: Vec<_> = ok_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::Model(ModelEvent::Usage { usage }) => Some(usage.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(usages.len(), 3, "2 step usages + 1 turn summary usage");
    let summary = usages.last().unwrap();
    assert_eq!(summary.input_tokens, 1500);
    assert_eq!(summary.cache_read_tokens, 700);
    assert_eq!(summary.output_tokens, 57);
    assert_eq!(summary.reasoning_tokens, Some(20));
    assert_eq!(
        summary.quota_bucket_id,
        Some(QuotaBucketId::new("agy:gemini"))
    );

    assert!(matches!(
        ok_events.last(),
        Some(BackendEvent::Model(ModelEvent::Finished {
            finish_reason,
            native_finish_reason: Some(native),
        })) if finish_reason == "stop" && native == "SUCCESS"
    ));
}

#[test]
fn evaluate_interactive_turn_handles_quiet_window_tool_steps_recovery_and_error_stall() {
    let quiet = Duration::from_millis(1500);
    let err_stall = Duration::from_secs(15);

    // 1. Empty / no USER_INPUT yet
    assert_eq!(
        evaluate_interactive_turn(&[], Duration::from_secs(5), quiet, err_stall, false, false),
        InteractiveTurnVerdict::Pending
    );
    assert!(matches!(
        evaluate_interactive_turn(&[], Duration::from_secs(0), quiet, err_stall, true, false),
        InteractiveTurnVerdict::Failed { .. }
    ));

    let user = json!({"step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": "hi"});
    assert_eq!(
        evaluate_interactive_turn(
            std::slice::from_ref(&user),
            Duration::from_secs(5),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Pending
    );

    // 2. Intermediate tool step does not finish turn
    let tool_step = json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "tool_calls": [{"name": "call_mcp_tool", "args": {"ServerName": "harness", "ToolName": "read"}}]
    });
    assert_eq!(
        evaluate_interactive_turn(
            &[user.clone(), tool_step.clone()],
            Duration::from_secs(10),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Pending
    );

    // 3. Final candidate waits for quiet window AND host_tool_active == false
    let final_step = json!({
        "step_index": 2,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "content": "all done"
    });
    let completed_steps = vec![user.clone(), tool_step, final_step.clone()];
    assert_eq!(
        evaluate_interactive_turn(
            &completed_steps,
            Duration::from_millis(900),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Pending
    );
    assert_eq!(
        evaluate_interactive_turn(
            &completed_steps,
            Duration::from_millis(2000),
            quiet,
            err_stall,
            false,
            true
        ),
        InteractiveTurnVerdict::Pending,
        "must not finish while a host MCP tool is still active"
    );
    assert_eq!(
        evaluate_interactive_turn(
            &completed_steps,
            Duration::from_millis(1500),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Completed {
            text: "all done".to_owned(),
            interrupts: 0
        }
    );

    // 4. Error step followed by recovery counts interrupts and succeeds
    let err_step = json!({"step_index": 1, "type": "ERROR_MESSAGE", "error": "network blip"});
    assert_eq!(
        evaluate_interactive_turn(
            &[user.clone(), err_step.clone(), final_step],
            Duration::from_millis(1500),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Completed {
            text: "all done".to_owned(),
            interrupts: 1
        }
    );

    // 5. Error step stalling without recovery fails after error_stall_timeout
    assert_eq!(
        evaluate_interactive_turn(
            &[user.clone(), err_step.clone()],
            Duration::from_secs(3),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Pending
    );
    assert_eq!(
        evaluate_interactive_turn(
            &[user, err_step],
            Duration::from_secs(15),
            quiet,
            err_stall,
            false,
            false
        ),
        InteractiveTurnVerdict::Failed {
            error: "network blip".to_owned()
        }
    );
}

#[test]
fn match_conversation_fork_detection_trusted_workspace_and_argv_helpers() {
    let tmp = TempDir::new("helpers");
    let brain = tmp.path().join("brain");
    std::fs::create_dir_all(&brain).unwrap();

    let long_prompt = format!("Working in D:/Harness\n\n{}", "X".repeat(260));
    write_transcript_lines(
        &brain,
        "old-conv",
        &[json!({"step_index": 0, "type": "USER_INPUT", "content": format!("<USER_REQUEST>\n{long_prompt}\n</USER_REQUEST>")})],
    );
    write_transcript_lines(
        &brain,
        "unrelated-conv",
        &[json!({"step_index": 0, "type": "USER_INPUT", "content": "<USER_REQUEST>\nsomething else\n</USER_REQUEST>"})],
    );
    write_transcript_lines(
        &brain,
        "target-conv",
        &[json!({"step_index": 0, "type": "USER_INPUT", "content": format!("<USER_REQUEST>\n{long_prompt}\n</USER_REQUEST>")})],
    );

    let mut known = HashSet::new();
    known.insert("old-conv".to_owned());
    assert_eq!(
        match_new_conversation(&brain, &known, &long_prompt).as_deref(),
        Some("target-conv")
    );
    assert_eq!(
        detect_resume_fork("expected-conv", &brain, &known, &long_prompt).as_deref(),
        Some("target-conv")
    );
    assert_eq!(
        detect_resume_fork("target-conv", &brain, &known, &long_prompt),
        None
    );

    // trustedWorkspaces preserves keys and avoids duplicates
    let settings_file = tmp.path().join("settings.json");
    std::fs::write(
        &settings_file,
        serde_json::to_string(&json!({
            "theme": "dark",
            "trustedWorkspaces": ["C:\\keep"]
        }))
        .unwrap(),
    )
    .unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    assert!(ensure_trusted_workspace(&proj, &settings_file).unwrap());
    assert!(!ensure_trusted_workspace(&proj, &settings_file).unwrap());
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_file).unwrap()).unwrap();
    assert_eq!(saved["theme"], "dark");
    assert_eq!(saved["trustedWorkspaces"].as_array().unwrap().len(), 2);

    // Interactive argv: -i on initial turn, omitted on --conversation resume, never --dangerously-skip-permissions
    let log_file = tmp.path().join("cli.log");
    let first_argv = build_interactive_argv(
        "gemini-4-hydrogen-low",
        "harness-s1",
        None,
        "{\"permissions\":{\"allow\":[]}}",
        Some(&log_file),
        Some("hello"),
    )
    .unwrap();
    assert!(first_argv.windows(2).any(|w| w == ["-i", "hello"]));
    assert!(!first_argv.iter().any(|a| a.starts_with("--print")));
    assert!(!first_argv.iter().any(|a| a == "--dangerously-skip-permissions"));

    let resume_argv = build_interactive_argv(
        "gemini-4-hydrogen-low",
        "harness-s1",
        Some("conv-1"),
        "{\"permissions\":{\"allow\":[]}}",
        Some(&log_file),
        Some("hello"),
    )
    .unwrap();
    assert!(resume_argv.windows(2).any(|w| w == ["--conversation", "conv-1"]));
    assert!(!resume_argv.iter().any(|a| a == "-i"));

    assert_eq!(
        expected_agy_backend_label("gemini-4-hydrogen-xhigh").as_deref(),
        Some("Gemini 4 Hydrogen (XHigh)")
    );
    assert_eq!(
        confirm_model_switch_in_log(
            "Resolving model gemini-4-hydrogen-medium\nPropagating selected model override to backend: label=\"Gemini 4 Hydrogen (Medium)\"",
            "gemini-4-hydrogen-medium"
        ),
        Some(true)
    );
    assert_eq!(
        confirm_model_switch_in_log("Unknown model ID: bad-model", "bad-model"),
        Some(false)
    );
    assert!(is_agy_resume_ready(
        "Starting conversation update stream for conv-1\nFull redraw completed",
        "conv-1"
    ));
}

#[derive(Clone, Copy, PartialEq)]
enum Mode { Normal, SpawnError, Crash, Silent, Unfinished, WrongConversation, QuietGeneration, MissingInit, DuplicateInit }

struct Fake {
    brain: PathBuf,
    mode: Mutex<Mode>,
    launches: Arc<Mutex<Vec<(u32, Vec<String>)>>>,
    inputs: Arc<Mutex<Vec<(u32, String)>>>,
    killed: Arc<Mutex<Vec<u32>>>,
    senders: Arc<Mutex<Vec<mpsc::UnboundedSender<String>>>>,
    print: AtomicUsize,
    next: AtomicU32,
    warm_delay_ms: AtomicU64,
}
impl Fake {
    fn new(brain: PathBuf) -> Arc<Self> {
        Arc::new(Self { brain, mode: Mutex::new(Mode::Normal), launches: Default::default(), inputs: Default::default(), killed: Default::default(), senders: Default::default(), print: AtomicUsize::new(0), next: AtomicU32::new(100), warm_delay_ms: AtomicU64::new(0) })
    }
}
fn frame(tx: &mpsc::UnboundedSender<String>, value: Value) { let _ = tx.send(value.to_string()); }
struct Input(Box<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>);
impl ResidentStdin for Input { fn write_line(&self, line: &str) -> std::io::Result<()> { (self.0)(line) } }
impl AgyCommandRunner for Fake {
    fn version(&self, _: &Path) -> Result<String, ProviderError> { Ok("agy 1.5.15".into()) }
    fn usage(&self, _: &Path) -> Result<String, ProviderError> { Ok("{}".into()) }
    fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> { Ok(()) }
    fn spawn_turn(&self, _: &Path, _: &[String], _: &Path, _: &str, _: &[(String, String)]) -> Result<SpawnedAgyTurn, ProviderError> {
        self.print.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Protocol { message: "print path fixture".into() })
    }
    fn spawn_resident(&self, _: &Path, args: &[String], _: &Path, _: &[(String, String)]) -> Result<SpawnedAgyResident, ProviderError> {
        let pid = self.next.fetch_add(1, Ordering::SeqCst);
        self.launches.lock().unwrap().push((pid, args.to_vec()));
        let mode = *self.mode.lock().unwrap();
        if mode == Mode::SpawnError { return Err(ProviderError::Protocol { message: "no job".into() }); }
        let cid = args.windows(2).find(|a| a[0] == "--conversation").map(|a| a[1].clone()).unwrap_or_else(|| format!("conv-{pid}"));
        let cid = if mode == Mode::DuplicateInit { "conv-100".to_owned() } else { cid };
        let model = args.windows(2).find(|a| a[0] == "--model").unwrap()[1].clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let delay = self.warm_delay_ms.load(Ordering::SeqCst);
        if delay != 0 { std::thread::sleep(Duration::from_millis(delay)); }
        if mode == Mode::MissingInit {
            frame(&tx, json!({"event":"result", "result":{"conversation_id":"unconfirmed"}}));
        } else {
            frame(&tx, json!({"event":"init", "conversation_id":cid, "init":{"model":model}}));
        }
        let tx = Arc::new(Mutex::new(Some(tx)));
        let pipe_tx = tx.clone();
        let brain = self.brain.clone();
        let inputs = self.inputs.clone();
        let killed = self.killed.clone();
        let senders = self.senders.clone();
        Ok(SpawnedAgyResident { pid, stdout: rx, kill: Box::new(move || {
            killed.lock().unwrap().push(pid);
            tx.lock().unwrap().take();
        }), stdin: Arc::new(Input(Box::new(move |line| {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["event"], "user");
            let prompt = v["message"]["content"].as_str().unwrap();
            inputs.lock().unwrap().push((pid, prompt.to_owned()));
            let mut sender = pipe_tx.lock().unwrap();
            let Some(tx) = sender.as_ref() else { return Err(std::io::ErrorKind::BrokenPipe.into()); };
            if mode == Mode::Silent { return Ok(()); }
            let index = read_transcript_steps(&brain, &cid).len();
            append_transcript_line(&brain, &cid, &json!({"step_index":index,"type":"USER_INPUT","content":prompt}));
            let cid_out = if mode == Mode::WrongConversation { "wrong" } else { &cid };
            frame(tx, json!({"event":"step_update","step_update":{"conversation_id":cid_out,"step_type":"user_input","step_index":index,"state":"DONE"}}));
            if mode == Mode::Crash { sender.take(); return Ok(()); }
            if matches!(mode, Mode::Unfinished | Mode::QuietGeneration) {
                senders.lock().unwrap().push(tx.clone());
                return Ok(());
            }
            append_transcript_line(&brain, &cid, &json!({"step_index":index+1,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":prompt,"thinking": format!("thought:{prompt}")}));
            for delta in ["reply:", prompt] {
                frame(tx, json!({"event":"step_update","step_update":{"conversation_id":cid,"step_type":"agent_response","state":"ACTIVE","text_delta":delta}}));
            }
            result(tx, &cid, prompt);
            Ok(())
        }))) })
    }
}
fn result(tx: &mpsc::UnboundedSender<String>, cid: &str, text: &str) {
    frame(tx, json!({"event":"result","result":{"conversation_id":cid,"status":"SUCCESS","response":text}}));
}
fn test_bridge(tmp: &TempDir, mode: Mode) -> (AgyBridge, Arc<Fake>) {
    let brain = tmp.path().join("brain");
    let fake = Fake::new(brain.clone());
    *fake.mode.lock().unwrap() = mode;
    let bridge = AgyBridge::with_runner(AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, brain_dir: Some(brain), max_concurrent_turns: 8, transcript_stall_timeout: Duration::from_millis(150), turn_timeout: Duration::from_millis(200), ..Default::default() }, fake.clone());
    (bridge, fake)
}
const MODEL: &str = "gemini-4-hydrogen-low";
const CARBON: &str = "gemini-4-carbon-low";
async fn turn(b: &AgyBridge, tmp: &TempDir, sid: &str, run: &str, model: &str, text: &str) -> harness_providers::BackendStream {
    turn_at(b, tmp.path(), sid, run, model, text).await
}
async fn turn_at(b: &AgyBridge, cwd: &Path, sid: &str, run: &str, model: &str, text: &str) -> harness_providers::BackendStream {
    b.run_turn_with_options(sid, run, model, cwd.to_string_lossy(), vec![], text,
        AgyTurnOptions { resident: true, ..Default::default() }, CancellationToken::new()).await.unwrap()
}
async fn until(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async { while !f() { tokio::time::sleep(Duration::from_millis(10)).await; } }).await.unwrap();
}
fn finished(e: &[Result<BackendEvent, ProviderError>]) -> bool { e.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))) }
fn deltas(e: &[Result<BackendEvent, ProviderError>]) -> String { e.iter().filter_map(|e| match e { Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) => Some(text.as_str()), _=>None }).collect() }
fn thoughts(e: &[Result<BackendEvent, ProviderError>]) -> Vec<&str> { e.iter().filter_map(|e| match e { Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text.as_str()), _=>None }).collect() }

#[tokio::test]
async fn resident_multi_turn_reuses_and_only_emits_current_thinking() {
    let tmp = TempDir::new("multi"); let (b, f) = test_bridge(&tmp, Mode::Normal);
    for i in 0..5 {
        let text = format!("turn-{i}");
        let e = collect_stream(turn(&b, &tmp, "s", &text, MODEL, &text).await).await;
        assert!(finished(&e)); assert_eq!(deltas(&e), format!("reply:{text}"));
        assert_eq!(thoughts(&e), vec![format!("thought:{text}")]);
    }
    assert_eq!(f.launches.lock().unwrap().len(), 1);
    b.close_session("s"); assert_eq!(*f.killed.lock().unwrap(), [100]);
}

#[tokio::test]
async fn resident_model_switch_prewarms_once_without_slash_command() {
    let tmp = TempDir::new("model"); let (b, f) = test_bridge(&tmp, Mode::Normal);
    assert!(finished(&collect_stream(turn(&b, &tmp, "s", "a", MODEL, "first").await).await));
    f.warm_delay_ms.store(120, Ordering::SeqCst);
    b.prewarm_resident_model("s", CARBON);
    until(|| f.launches.lock().unwrap().len() == 2).await;
    let e = collect_stream(turn(&b, &tmp, "s", "b", CARBON, "second").await).await;
    assert!(finished(&e));
    let launched = f.launches.lock().unwrap();
    assert_eq!(launched.len(), 2);
    assert!(launched[1].1.windows(2).any(|a| a == ["--conversation", "conv-100"]));
    assert!(launched[1].1.windows(2).any(|a| a == ["--model", CARBON]));
    assert!(f.inputs.lock().unwrap().iter().all(|(_, t)| !t.starts_with("/model")));
}

#[tokio::test]
async fn resident_cancel_kills_old_stream_and_prewarms_next_without_old_deltas() {
    let tmp = TempDir::new("cancel"); let (b, f) = test_bridge(&tmp, Mode::Unfinished);
    let s = turn(&b, &tmp, "s", "a", MODEL, "old").await;
    until(|| !f.senders.lock().unwrap().is_empty()).await;
    assert!(!b.cancel_resident_run_now("s", "stale"));
    *f.mode.lock().unwrap() = Mode::Normal;
    f.warm_delay_ms.store(120, Ordering::SeqCst);
    assert!(b.cancel_resident_run_now("s", "a"));
    let e = collect_stream(s).await;
    assert!(e.iter().any(|e| matches!(e, Err(ProviderError::Cancelled))));
    assert_eq!(*f.killed.lock().unwrap(), [100]);
    until(|| f.launches.lock().unwrap().len() == 2).await;
    result(&f.senders.lock().unwrap()[0], "conv-100", "stale-output");
    let e = collect_stream(turn(&b, &tmp, "s", "b", MODEL, "next").await).await;
    assert!(finished(&e)); assert!(deltas(&e).ends_with("next")); assert!(!deltas(&e).contains("stale-output"));
    assert_eq!(f.launches.lock().unwrap().len(), 2);
    assert_eq!(b.session_conversation_id("s").as_deref(), Some("conv-100"));
}

#[tokio::test]
async fn resident_cancel_during_model_prewarm_drops_late_owner() {
    let tmp = TempDir::new("late"); let (b, f) = test_bridge(&tmp, Mode::Normal);
    assert!(finished(&collect_stream(turn(&b, &tmp, "s", "a", MODEL, "first").await).await));
    f.warm_delay_ms.store(250, Ordering::SeqCst); b.prewarm_resident_model("s", CARBON);
    let s = turn(&b, &tmp, "s", "b", CARBON, "unsent").await;
    assert!(b.cancel_resident_run_now("s", "b"));
    let e = collect_stream(s).await;
    assert!(e.iter().any(|e| matches!(e, Err(ProviderError::Cancelled))));
    until(|| f.killed.lock().unwrap().contains(&101)).await;
    assert_eq!(f.inputs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn resident_falls_back_only_before_dispatch() {
    for mode in [Mode::SpawnError, Mode::Crash, Mode::Silent, Mode::WrongConversation] {
        let tmp = TempDir::new("fallback"); let (b, f) = test_bridge(&tmp, mode);
        let e = collect_stream(turn(&b, &tmp, "s", "a", MODEL, "message").await).await;
        if mode == Mode::SpawnError {
            assert_eq!(f.print.load(Ordering::SeqCst), 1);
            assert!(e.iter().any(|x| matches!(x, Ok(BackendEvent::Warning { message }) if message.contains("AGY_RESIDENT_FALLBACK"))));
        } else {
            assert_eq!(f.print.load(Ordering::SeqCst), 0);
            assert!(e.iter().any(|x| matches!(x, Err(ProviderError::Transport { message, retryable:false }) if message.contains("AGY_RESIDENT_NOT_REPLAYED"))));
            assert_eq!(b.session_conversation_id("s").as_deref(), Some("conv-100"));
        }
        assert!(!b.has_resident_process("s"));
    }
}

#[tokio::test]
async fn resident_identical_prompts_do_not_race_or_have_a_process_limit() {
    let tmp = TempDir::new("isolate"); let (b, f) = test_bridge(&tmp, Mode::Normal);
    let mut streams = Vec::new();
    for i in 0..5 { streams.push((format!("s{i}"), turn(&b, &tmp, &format!("s{i}"), "r", MODEL, "same").await)); }
    let mut ids = HashSet::new();
    for (sid, stream) in streams {
        assert!(finished(&collect_stream(stream).await));
        assert!(ids.insert(b.session_conversation_id(&sid).unwrap()));
    }
    assert_eq!(f.launches.lock().unwrap().len(), 5);
    b.shutdown(Duration::from_secs(2)).await;
    assert_eq!(f.killed.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn resident_ack_without_result_expires_without_replay() {
    let tmp = TempDir::new("ack-no-result");
    let brain = tmp.path().join("brain");
    let fake = Fake::new(brain.clone());
    *fake.mode.lock().unwrap() = Mode::Unfinished;
    let bridge = AgyBridge::with_runner(AgyBridgeConfig {
        agents_dir: None, auto_register_mcp: false, brain_dir: Some(brain),
        idle_timeout: Duration::from_millis(200), ..Default::default()
    }, fake.clone());
    let stream = turn(&bridge, &tmp, "s", "r", MODEL, "test").await;
    let events = tokio::time::timeout(Duration::from_secs(5), collect_stream(stream)).await.unwrap();
    assert!(events.iter().any(|e| matches!(e, Err(ProviderError::Transport { message, retryable: false }) if message.contains("idle after acknowledgment"))));
    assert_eq!(fake.inputs.lock().unwrap().len(), 1);
    assert_eq!(fake.print.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resident_result_is_readiness_and_admitted_long_turn_is_not_timed_out() {
    let tmp = TempDir::new("quiet"); let (b, f) = test_bridge(&tmp, Mode::QuietGeneration);
    let s = turn(&b, &tmp, "s", "a", MODEL, "slow").await;
    until(|| !f.senders.lock().unwrap().is_empty()).await;
    let mut awaited = Box::pin(collect_stream(s));
    assert!(tokio::time::timeout(Duration::from_millis(350), &mut awaited).await.is_err());
    result(&f.senders.lock().unwrap()[0], "conv-100", "done");
    assert!(finished(&awaited.await)); assert!(b.has_resident_process("s"));
}

#[tokio::test]
async fn resident_disabling_drains_active_turn_and_kills_idle_process() {
    let tmp = TempDir::new("disable"); let (b, f) = test_bridge(&tmp, Mode::Unfinished);
    let s = turn(&b, &tmp, "s", "a", MODEL, "active").await;
    until(|| !f.senders.lock().unwrap().is_empty()).await;
    b.set_resident_enabled("s", false);
    assert!(f.killed.lock().unwrap().is_empty());
    result(&f.senders.lock().unwrap()[0], "conv-100", "done");
    assert!(finished(&collect_stream(s).await)); assert!(!b.has_resident_process("s"));
    b.set_resident_enabled("s", true); *f.mode.lock().unwrap() = Mode::Normal;
    assert!(finished(&collect_stream(turn(&b, &tmp, "s", "b", MODEL, "live").await).await));
    b.set_resident_enabled("s", false); assert!(!b.has_resident_process("s"));
}

#[tokio::test]
async fn resident_transcript_missing_or_replaced_never_replays_stale_thinking() {
    for replace in [false, true] {
        let tmp = TempDir::new("rewrite"); let (b, f) = test_bridge(&tmp, Mode::Normal);
        assert!(finished(&collect_stream(turn(&b, &tmp, "s", "a", MODEL, "old").await).await));
        let path = transcript_file_path(&f.brain, "conv-100");
        if replace {
            let replacement = path.with_extension("replacement");
            std::fs::write(&replacement, "{\"type\":\"PLANNER_RESPONSE\",\"thinking\":\"stale\"}\n").unwrap();
            std::fs::rename(replacement, &path).unwrap();
        } else { std::fs::remove_file(&path).unwrap(); }
        let e = collect_stream(turn(&b, &tmp, "s", "b", MODEL, "fresh").await).await;
        assert!(finished(&e)); assert!(!thoughts(&e).contains(&"stale"));
        assert_eq!(f.print.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn resident_does_not_complete_on_body_before_result() {
    let tmp = TempDir::new("missing-result"); let (b, f) = test_bridge(&tmp, Mode::Unfinished);
    let s = turn(&b, &tmp, "s", "a", MODEL, "prompt").await;
    until(|| !f.senders.lock().unwrap().is_empty()).await;
    frame(&f.senders.lock().unwrap()[0], json!({"event":"step_update","step_update":{"conversation_id":"conv-100","step_type":"agent_response","state":"DONE","text_delta":"body"}}));
    let mut awaited = Box::pin(collect_stream(s));
    assert!(tokio::time::timeout(Duration::from_millis(240), &mut awaited).await.is_err());
    b.set_resident_enabled("s", false);
    result(&f.senders.lock().unwrap()[0], "conv-100", "body");
    let events = awaited.await;
    assert!(finished(&events)); assert_eq!(deltas(&events), "body"); assert!(!b.has_resident_process("s"));
}

#[tokio::test]
async fn resident_unconfirmed_init_does_not_capture_checkpoint_or_dispatch() {
    let tmp = TempDir::new("unconfirmed"); let (b, f) = test_bridge(&tmp, Mode::MissingInit);
    let e = collect_stream(turn(&b, &tmp, "s", "a", MODEL, "message").await).await;
    assert_eq!(f.print.load(Ordering::SeqCst), 1);
    assert!(f.inputs.lock().unwrap().is_empty());
    assert!(!e.iter().any(|x| matches!(x, Ok(BackendEvent::CheckpointCaptured { .. }))));
    assert_eq!(b.session_conversation_id("s"), None);
}

#[tokio::test]
async fn resident_rejects_init_id_already_owned_by_another_session() {
    let tmp = TempDir::new("collision"); let (b, f) = test_bridge(&tmp, Mode::DuplicateInit);
    assert!(finished(&collect_stream(turn(&b, &tmp, "owner", "a", MODEL, "same").await).await));
    let e = collect_stream(turn(&b, &tmp, "other", "b", MODEL, "same").await).await;
    assert!(e.iter().any(|x| matches!(x, Err(ProviderError::Transport { retryable:false, .. }))));
    assert_eq!(f.print.load(Ordering::SeqCst), 0);
    assert_eq!(f.inputs.lock().unwrap().len(), 1);
    assert_eq!(b.session_conversation_id("other"), None);
    assert!(b.has_resident_process("owner"));
}

#[tokio::test]
async fn resident_replacement_during_turn_invalidates_reasoning_only() {
    let tmp = TempDir::new("active-rewrite"); let (b, f) = test_bridge(&tmp, Mode::Unfinished);
    let s = turn(&b, &tmp, "s", "a", MODEL, "same").await;
    until(|| !f.senders.lock().unwrap().is_empty()).await;
    // Give the incremental reader an opportunity to snapshot the first file.
    tokio::time::sleep(Duration::from_millis(110)).await;
    let path = transcript_file_path(&f.brain,"conv-100");
    let replacement = path.with_extension("replacement");
    let frames = [json!({"type":"USER_INPUT","content":"same"}),json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","thinking":"stale"})];
    std::fs::write(&replacement, format!("{}\n{}\n",frames[0],frames[1])).unwrap();
    std::fs::rename(replacement,path).unwrap();
    result(&f.senders.lock().unwrap()[0], "conv-100", "fresh body");
    let e = collect_stream(s).await;
    assert!(finished(&e)); assert_eq!(deltas(&e), "fresh body"); assert!(thoughts(&e).is_empty());
}

#[cfg(windows)]
#[derive(Default)]
struct Live(Mutex<Vec<(u32, Vec<String>)>>);
#[cfg(windows)]
impl AgyCommandRunner for Live {
    fn version(&self, bin: &Path) -> Result<String, ProviderError> { harness_providers::agy_bridge::SystemAgyCommandRunner.version(bin) }
    fn usage(&self, bin: &Path) -> Result<String, ProviderError> { harness_providers::agy_bridge::SystemAgyCommandRunner.usage(bin) }
    fn mcp_add(&self, bin: &Path, s: &str) -> Result<(), ProviderError> { harness_providers::agy_bridge::SystemAgyCommandRunner.mcp_add(bin,s) }
    fn spawn_turn(&self, _: &Path, _: &[String], _: &Path, _: &str, _: &[(String, String)]) -> Result<SpawnedAgyTurn, ProviderError> { panic!("live resident must not fall back") }
    fn spawn_resident(&self, bin: &Path, args: &[String], cwd: &Path, env: &[(String, String)]) -> Result<SpawnedAgyResident, ProviderError> {
        let process = harness_providers::agy_bridge::SystemAgyCommandRunner.spawn_resident(bin,args,cwd,env)?;
        self.0.lock().unwrap().push((process.pid,args.to_vec()));
        Ok(process)
    }
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "paid AGY live acceptance"]
async fn live_resident_stream_acceptance() {
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let live = Arc::new(Live::default());
    let b = AgyBridge::with_runner(AgyBridgeConfig { auto_register_mcp:false, ..Default::default() }, live.clone());
    let sid=format!("live-json-{}",std::process::id());
    for (i, prompt) in ["只回复：一", "只回复：二", "只回复：三", "只回复：四", "只回复：五", "用约300个汉字介绍北斗七星，不调用工具", "从1数到2000，每个数字一行"].into_iter().enumerate() {
        let start=std::time::Instant::now();
        let mut s=turn_at(&b,&cwd,&sid,&i.to_string(),MODEL,prompt).await;
        let mut first=None; let mut counts=(0,0); let mut body=String::new(); let mut done=false;
        tokio::time::timeout(Duration::from_secs(210), async {
            while let Some(e)=std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await {
                match e.unwrap() {
                    BackendEvent::Model(ModelEvent::TextDelta{text}) => { first.get_or_insert(start.elapsed());counts.0+=1;body.push_str(&text); }
                    BackendEvent::Model(ModelEvent::ReasoningDelta{..}) => counts.1+=1,
                    BackendEvent::Model(ModelEvent::Finished{..}) => done=true,
                    _=>{},
                }
            }
        }).await.unwrap();
        eprintln!("round {} pid={} first={first:?} counts={counts:?} total={:?} last={:?}",i+1,live.0.lock().unwrap()[0].0,start.elapsed(),body.lines().last().map(|x| x.chars().take(14).collect::<String>()));
        assert!(done && counts.0>0);
        if i==5 { assert!(counts.0>1); }
        if i==6 { assert!(body.trim_end().ends_with("2000")); }
    }
    assert_eq!(live.0.lock().unwrap().len(),1);
    let cid=b.session_conversation_id(&sid).unwrap();
    let mut s=turn_at(&b,&cwd,&sid,"cancel",MODEL,"输出1到500，一行一个").await;
    tokio::time::timeout(Duration::from_secs(45),async { while let Some(e)=std::future::poll_fn(|cx|s.as_mut().poll_next(cx)).await { if matches!(e,Ok(BackendEvent::Model(ModelEvent::TextDelta{..}))) { break; } } }).await.unwrap();
    let stop=std::time::Instant::now();
    assert!(b.cancel_resident_run_now(&sid,"cancel"));
    assert!(collect_stream(s).await.iter().any(|x| matches!(x,Err(ProviderError::Cancelled))));
    eprintln!("cancel {:?}",stop.elapsed());
    let start=std::time::Instant::now();
    let mut next=turn_at(&b,&cwd,&sid,"after",MODEL,"只回复 K7").await;
    let mut text=String::new(); let mut first=None;
    while let Some(e)=std::future::poll_fn(|cx|next.as_mut().poll_next(cx)).await {
        if let BackendEvent::Model(ModelEvent::TextDelta{text:t})=e.unwrap() { first.get_or_insert(start.elapsed()); text.push_str(&t); }
    }
    assert_eq!(text.trim(),"K7"); assert_eq!(b.session_conversation_id(&sid).as_deref(),Some(cid.as_str()));
    assert_eq!(live.0.lock().unwrap().len(),2);
    eprintln!("after cancel first={first:?} pid={}",live.0.lock().unwrap()[1].0);
    b.prewarm_resident_model(&sid,CARBON);
    until(|| live.0.lock().unwrap().len()==3).await;
    let e=collect_stream(turn_at(&b,&cwd,&sid,"carbon",CARBON,"只回复 C7").await).await;
    assert!(finished(&e)); assert_eq!(deltas(&e).trim(),"C7"); assert_eq!(live.0.lock().unwrap().len(),3);
    let brain=harness_providers::agy_bridge::default_brain_dir().unwrap();
    let steps=read_transcript_steps(&brain,&cid);
    assert_eq!(steps.iter().rev().find(|s|s["type"]=="PLANNER_RESPONSE").unwrap()["model"],CARBON);
    eprintln!("carbon PID={} conversation preserved",live.0.lock().unwrap()[2].0);
    b.close_session(&sid);
}
