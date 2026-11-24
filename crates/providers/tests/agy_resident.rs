//! Fixture and mock unit tests for AGY background resident interactive mode.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_core::Stream;
use harness_providers::agy_bridge::{
    build_interactive_argv, confirm_model_switch_in_log, detect_resume_fork,
    ensure_trusted_workspace, evaluate_interactive_turn, expected_agy_backend_label,
    is_agy_resume_ready, match_new_conversation, transcript_file_path, AgyBridge, AgyBridgeConfig,
    AgyCommandRunner, AgyStreamParser, AgyTurnOptions, InteractiveTurnVerdict, PtyHostEvent,
    ResidentPtyStdin, SpawnedAgyResident, SpawnedAgyTurn,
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

type StdinHook = Arc<dyn Fn(&str) + Send + Sync>;

struct MockPtyStdin {
    lines: Arc<Mutex<Vec<String>>>,
    hook: StdinHook,
}

impl ResidentPtyStdin for MockPtyStdin {
    fn write_line(&self, json_line: &str) -> Result<(), ProviderError> {
        self.lines
            .lock()
            .unwrap()
            .push(json_line.trim().to_owned());
        (self.hook)(json_line.trim());
        Ok(())
    }
}

enum ResidentBehavior {
    Normal {
        conv_id: String,
        confirm_slash_model: bool,
        confirm_esc: bool,
    },
    SpawnError(String),
    CrashMidTurn {
        conv_id: String,
    },
    StallNoTranscript,
}

struct MockResidentRunner {
    brain_dir: PathBuf,
    behavior: Mutex<ResidentBehavior>,
    resident_spawns: AtomicUsize,
    print_spawns: AtomicUsize,
    resident_args_log: Mutex<Vec<Vec<String>>>,
    print_args_log: Mutex<Vec<Vec<String>>>,
    stdin_history: Arc<Mutex<Vec<String>>>,
    killed_pids: Arc<Mutex<Vec<u32>>>,
    next_pid: AtomicU32,
    confirm_completion: Arc<std::sync::atomic::AtomicBool>,
    confirm_cancel_ready: Arc<std::sync::atomic::AtomicBool>,
    report_conversation: Arc<std::sync::atomic::AtomicBool>,
}

impl MockResidentRunner {
    fn new(brain_dir: PathBuf, behavior: ResidentBehavior) -> Arc<Self> {
        Arc::new(Self {
            brain_dir,
            behavior: Mutex::new(behavior),
            resident_spawns: AtomicUsize::new(0),
            print_spawns: AtomicUsize::new(0),
            resident_args_log: Mutex::new(Vec::new()),
            print_args_log: Mutex::new(Vec::new()),
            stdin_history: Arc::new(Mutex::new(Vec::new())),
            killed_pids: Arc::new(Mutex::new(Vec::new())),
            next_pid: AtomicU32::new(1000),
            confirm_completion: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            confirm_cancel_ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            report_conversation: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })
    }
}

fn append_cli_log(file: Option<&Path>, line: &str) {
    use std::io::Write;
    if let Some(file) = file {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
        writeln!(f, "{line}").unwrap();
    }
}

fn log_submission(file: Option<&Path>, cid: &str) {
    append_cli_log(file, &format!("I1123 04:07:35.804469 191 latency_breakdown.go:168] SEND_USER_CASCADE_MESSAGE_LATENCY latency breakdown: map[cascade_id:{cid} blocking:false]"));
}

fn log_completion(file: Option<&Path>, cid: &str) {
    append_cli_log(file, &format!("I1123 04:04:32.343323 1368 conversation_manager.go:1494] Stream completed for {cid}, clearing ResponsePending"));
}

impl AgyCommandRunner for MockResidentRunner {
    fn version(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
        Ok("agy 1.5.15".to_owned())
    }

    fn usage(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
        Ok("{}".to_owned())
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
        _env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        self.print_spawns.fetch_add(1, Ordering::SeqCst);
        self.print_args_log.lock().unwrap().push(args.to_vec());
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let prompt = serde_json::from_str::<Value>(stdin_payload.trim())
            .ok()
            .and_then(|v| v["message"]["content"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let conv = args
            .windows(2)
            .find(|w| w[0] == "--conversation")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| "conv-fallback-print".to_owned());

        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(
            json!({"event": "init", "conversation_id": conv}).to_string() + "\n",
        );
        let _ = tx.send(
            json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": conv,
                    "step_index": 1,
                    "state": "ACTIVE",
                    "step_type": "agent_response",
                    "text_delta": format!("print-fallback:{prompt}")
                }
            })
            .to_string()
                + "\n",
        );
        let _ = tx.send(
            json!({
                "event": "result",
                "result": {
                    "conversation_id": conv,
                    "status": "SUCCESS",
                    "response": format!("print-fallback:{prompt}"),
                    "usage": {"input_tokens": 100, "output_tokens": 10, "cache_read_tokens": 0}
                }
            })
            .to_string()
                + "\n",
        );
        drop(tx);
        let killed = Arc::clone(&self.killed_pids);
        Ok(SpawnedAgyTurn {
            pid,
            stdout_lines: rx,
            stderr_handle: std::thread::spawn(String::new),
            wait_handle: std::thread::spawn(|| Some(0)),
            kill_fn: Box::new(move |p| killed.lock().unwrap().push(p)),
        })
    }

    fn spawn_resident(
        &self,
        _pty_script: &Path,
        _agy_bin: &Path,
        args: &[String],
        _cwd: &Path,
        _screen_log: Option<&Path>,
        _env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        self.resident_spawns.fetch_add(1, Ordering::SeqCst);
        self.resident_args_log.lock().unwrap().push(args.to_vec());

        let host_pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let agy_pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let log_file = args
            .windows(2)
            .find(|w| w[0] == "--log-file")
            .map(|w| PathBuf::from(&w[1]));
        let initial_prompt = args
            .windows(2)
            .find(|w| w[0] == "-i")
            .map(|w| w[1].clone());
        let resumed_conv = args
            .windows(2)
            .find(|w| w[0] == "--conversation")
            .map(|w| w[1].clone());

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let killed = Arc::clone(&self.killed_pids);
        let stdin_history = Arc::clone(&self.stdin_history);
        let brain_dir = self.brain_dir.clone();

        let guard = self.behavior.lock().unwrap();
        match &*guard {
            ResidentBehavior::SpawnError(msg) => {
                return Err(ProviderError::Transport {
                    message: msg.clone(),
                    retryable: true,
                });
            }
            ResidentBehavior::StallNoTranscript => {
                let _ = ev_tx.send(PtyHostEvent::Started { pid: agy_pid });
                let tx_keep = ev_tx.clone();
                let hook: StdinHook = Arc::new(move |line| {
                    if line.contains("\"kill\"") {
                        let _ = tx_keep.send(PtyHostEvent::Exit { code: Some(0) });
                    }
                });
                return Ok(SpawnedAgyResident {
                    host_pid,
                    stdin: Arc::new(MockPtyStdin {
                        lines: stdin_history,
                        hook,
                    }),
                    events: ev_rx,
                    stderr_buf: Arc::new(Mutex::new(String::new())),
                    kill_fn: Arc::new(move |p| killed.lock().unwrap().push(p)),
                });
            }
            ResidentBehavior::CrashMidTurn { conv_id } => {
                let cid = conv_id.clone();
                let _ = ev_tx.send(PtyHostEvent::Started { pid: agy_pid });
                if let Some(p) = initial_prompt {
                    log_submission(log_file.as_deref(), &cid);
                    append_transcript_line(
                        &brain_dir,
                        &cid,
                        &json!({"step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": p}),
                    );
                }
                let tx_crash = ev_tx.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(25));
                    let _ = tx_crash.send(PtyHostEvent::Exit { code: Some(137) });
                });
                let hook: StdinHook = Arc::new(move |_| {});
                return Ok(SpawnedAgyResident {
                    host_pid,
                    stdin: Arc::new(MockPtyStdin {
                        lines: stdin_history,
                        hook,
                    }),
                    events: ev_rx,
                    stderr_buf: Arc::new(Mutex::new("mock crash".to_owned())),
                    kill_fn: Arc::new(move |p| killed.lock().unwrap().push(p)),
                });
            }
            ResidentBehavior::Normal {
                conv_id,
                confirm_slash_model,
                confirm_esc,
            } => {
                let cid = resumed_conv.clone().unwrap_or_else(|| conv_id.clone());
                let confirm_model = *confirm_slash_model;
                let confirm_esc = *confirm_esc;
                let _ = ev_tx.send(PtyHostEvent::Started { pid: agy_pid });

                if let Some(ref lf) = log_file {
                    let mut init_log = String::from("Full redraw completed\n");
                    if let Some(ref rc) = resumed_conv {
                        init_log.push_str(&format!(
                            "Starting conversation update stream for {rc}\nFull redraw completed\n"
                        ));
                    }
                    let _ = std::fs::write(lf, init_log);
                }

                let step_seq = Arc::new(AtomicUsize::new(0));
                let complete = Arc::clone(&self.confirm_completion);
                let cancel_ready = Arc::clone(&self.confirm_cancel_ready);
                let report = Arc::clone(&self.report_conversation);
                if let Some(p) = initial_prompt {
                    if report.load(Ordering::SeqCst) { log_submission(log_file.as_deref(), &cid); }
                    let s0 = step_seq.fetch_add(2, Ordering::SeqCst);
                    append_transcript_line(
                        &brain_dir,
                        &cid,
                        &json!({"step_index": s0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": p}),
                    );
                    if !p.contains("HANG_FOR_CANCEL") {
                        append_transcript_line(
                            &brain_dir,
                            &cid,
                            &json!({
                                "step_index": s0 + 1,
                                "type": "PLANNER_RESPONSE",
                                "source": "MODEL",
                                "status": "DONE",
                                "content": format!("resident-ok:{p}"),
                                "input_tokens": 200,
                                "cache_read_tokens": 50,
                                "output_tokens": 12
                            }),
                        );
                        if complete.load(Ordering::SeqCst) { log_completion(log_file.as_deref(), &cid); }
                    }
                }

                let tx_hook = ev_tx.clone();
                let lf_hook = log_file.clone();
                let brain_hook = brain_dir.clone();
                let cid_hook = cid.clone();
                let seq_hook = Arc::clone(&step_seq);
                let hook: StdinHook = Arc::new(move |line| {
                    let Ok(msg) = serde_json::from_str::<Value>(line) else {
                        return;
                    };
                    match msg["type"].as_str().unwrap_or("") {
                        "kill" => {
                            let _ = tx_hook.send(PtyHostEvent::Exit { code: Some(0) });
                        }
                        "esc" => {
                            if confirm_esc {
                                if let Some(ref lf) = lf_hook {
                                    use std::io::Write;
                                    if let Ok(mut f) =
                                        std::fs::OpenOptions::new().create(true).append(true).open(lf)
                                    {
                                        let _ = writeln!(
                                            f,
                                            "Cancelling in-progress response for conversation {cid_hook}"
                                        );
                                    }
                                }
                                if cancel_ready.load(Ordering::SeqCst) { log_completion(lf_hook.as_deref(), &cid_hook); }
                            }
                        }
                        "input" => {
                            let text = msg["text"].as_str().unwrap_or("");
                            if let Some(target_model) = text.strip_prefix("/model ") {
                                if confirm_model && !target_model.contains("high") {
                                    if let Some(ref lf) = lf_hook {
                                        use std::io::Write;
                                        let label = expected_agy_backend_label(target_model)
                                            .unwrap_or_else(|| target_model.to_owned());
                                        if let Ok(mut f) = std::fs::OpenOptions::new()
                                            .create(true)
                                            .append(true)
                                            .open(lf)
                                        {
                                            let _ = writeln!(f, "Resolving model {target_model}");
                                            let _ = writeln!(
                                                f,
                                                "Propagating selected model override to backend: label=\"{label}\""
                                            );
                                        }
                                    }
                                }
                            } else {
                                if report.load(Ordering::SeqCst) { log_submission(lf_hook.as_deref(), &cid_hook); }
                                let s = seq_hook.fetch_add(2, Ordering::SeqCst);
                                append_transcript_line(
                                    &brain_hook,
                                    &cid_hook,
                                    &json!({"step_index": s, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": text}),
                                );
                                if !text.contains("HANG_FOR_CANCEL") {
                                    append_transcript_line(
                                        &brain_hook,
                                        &cid_hook,
                                        &json!({
                                            "step_index": s + 1,
                                            "type": "PLANNER_RESPONSE",
                                            "source": "MODEL",
                                            "status": "DONE",
                                            "content": format!("resident-ok:{text}"),
                                            "input_tokens": 300,
                                            "cache_read_tokens": 180,
                                            "output_tokens": 16
                                        }),
                                    );
                                    if complete.load(Ordering::SeqCst) { log_completion(lf_hook.as_deref(), &cid_hook); }
                                }
                            }
                        }
                        _ => {}
                    }
                });

                Ok(SpawnedAgyResident {
                    host_pid,
                    stdin: Arc::new(MockPtyStdin {
                        lines: stdin_history,
                        hook,
                    }),
                    events: ev_rx,
                    stderr_buf: Arc::new(Mutex::new(String::new())),
                    kill_fn: Arc::new(move |p| killed.lock().unwrap().push(p)),
                })
            }
        }
    }
}

fn fast_test_config(tmp: &TempDir) -> AgyBridgeConfig {
    let brain = tmp.path().join("brain");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&brain).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    AgyBridgeConfig {
        agents_dir: None,
        auto_register_mcp: false,
        brain_dir: Some(brain),
        settings_path: Some(tmp.path().join("settings.json")),
        log_dir: Some(logs),
        interactive_quiet_period: Duration::from_millis(30),
        interactive_error_stall_timeout: Duration::from_millis(80),
        transcript_stall_timeout: Duration::from_millis(90),
        model_switch_timeout: Duration::from_millis(80),
        resume_ready_timeout: Duration::from_millis(80),
        esc_interrupt_timeout: Duration::from_millis(80),
        transcript_poll_interval: Duration::from_millis(10),
        ..AgyBridgeConfig::default()
    }
}

async fn wait_until(mut test: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !test() { tokio::time::sleep(Duration::from_millis(5)).await; }
    }).await.expect("condition not reached");
}

fn assert_not_replayed(events: &[Result<BackendEvent, ProviderError>]) {
    assert!(events.iter().any(|e| matches!(e, Err(ProviderError::Transport { message, retryable: false })
        if message.contains("AGY_RESIDENT_NOT_REPLAYED"))));
    assert!(!events.iter().any(|e| matches!(e, Ok(BackendEvent::Warning { message })
        if message.contains("AGY_RESIDENT_FALLBACK"))));
    assert!(!events.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
}

#[tokio::test]
async fn resident_multi_turn_reuses_single_process_without_respawn_and_cleans_on_close() {
    let tmp = TempDir::new("multiturn");
    let cfg = fast_test_config(&tmp);
    let runner = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::Normal {
            conv_id: "conv-multi-1".to_owned(),
            confirm_slash_model: true,
            confirm_esc: true,
        },
    );
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let cwd = tmp.path().to_string_lossy().into_owned();

    // Turn 1: spawns resident with -i
    let s1 = bridge
        .run_turn_with_options(
            "ses-multi",
            "run-1",
            "gemini-4-hydrogen-low",
            &cwd,
            vec![],
            "first question",
            AgyTurnOptions {
                mcp_env: None,
                resident: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let evs1 = collect_stream(s1).await;
    assert_eq!(runner.resident_spawns.load(Ordering::SeqCst), 1);
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
    assert!(bridge.has_resident_process("ses-multi"));
    assert_eq!(
        bridge.session_conversation_id("ses-multi").as_deref(),
        Some("conv-multi-1")
    );
    assert!(evs1.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "resident-ok:first question"
    )));

    // Turn 2: reuses the SAME resident process via PTY stdin (no second spawn!)
    let s2 = bridge
        .run_turn_with_options(
            "ses-multi",
            "run-2",
            "gemini-4-hydrogen-low",
            &cwd,
            vec![],
            "second question",
            AgyTurnOptions {
                mcp_env: None,
                resident: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let evs2 = collect_stream(s2).await;
    assert_eq!(
        runner.resident_spawns.load(Ordering::SeqCst),
        1,
        "second turn must reuse resident process without respawning"
    );
    assert!(evs2.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "resident-ok:second question"
    )));
    assert!(!evs2.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text.contains("first question")
    )));

    // Deleting/closing session kills resident process
    bridge.close_session("ses-multi");
    assert!(!bridge.has_resident_process("ses-multi"));
    assert_eq!(runner.killed_pids.lock().unwrap().as_slice(), &[1000]);
}

#[tokio::test]
async fn resident_model_switch_prefers_slash_model_and_restarts_same_conv_when_unconfirmed() {
    let tmp = TempDir::new("modelswitch");
    let cfg = fast_test_config(&tmp);
    let runner = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::Normal {
            conv_id: "conv-model-1".to_owned(),
            confirm_slash_model: true,
            confirm_esc: true,
        },
    );
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let cwd = tmp.path().to_string_lossy().into_owned();

    // Turn 1 on low
    let _ = collect_stream(
        bridge
            .run_turn_with_options(
                "ses-model",
                "r1",
                "gemini-4-hydrogen-low",
                &cwd,
                vec![],
                "q1",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(runner.resident_spawns.load(Ordering::SeqCst), 1);

    // Turn 2 switches to medium -> /model confirmed in log -> keeps process (spawns == 1)
    let evs2 = collect_stream(
        bridge
            .run_turn_with_options(
                "ses-model",
                "r2",
                "gemini-4-hydrogen-medium",
                &cwd,
                vec![],
                "q2",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        runner.resident_spawns.load(Ordering::SeqCst),
        1,
        "confirmed /model switch must keep existing resident process"
    );
    assert!(runner
        .stdin_history
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("/model gemini-4-hydrogen-medium")));
    assert!(evs2.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "resident-ok:q2"
    )));

    // Turn 3: disable /model confirmation -> must kill old resident and respawn with --model high --conversation conv-model-1
    *runner.behavior.lock().unwrap() = ResidentBehavior::Normal {
        conv_id: "conv-model-1".to_owned(),
        confirm_slash_model: false,
        confirm_esc: true,
    };
    let evs3 = collect_stream(
        bridge
            .run_turn_with_options(
                "ses-model",
                "r3",
                "gemini-4-hydrogen-high",
                &cwd,
                vec![],
                "q3",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        runner.resident_spawns.load(Ordering::SeqCst),
        2,
        "unconfirmed /model must restart resident process"
    );
    let second_args = runner.resident_args_log.lock().unwrap()[1].clone();
    assert!(second_args
        .windows(2)
        .any(|w| w == ["--model", "gemini-4-hydrogen-high"]));
    assert!(second_args
        .windows(2)
        .any(|w| w == ["--conversation", "conv-model-1"]));
    assert!(!second_args.iter().any(|a| a == "-i"));
    assert!(evs3.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "resident-ok:q3"
    )));
    bridge.close_session("ses-model");
}

#[tokio::test]
async fn resident_cancel_writes_esc_and_only_reuses_after_ready() {
    for ready in [false, true] {
    let tmp = TempDir::new("cancel");
    let cfg = fast_test_config(&tmp);
    let runner = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::Normal {
            conv_id: "conv-cancel-1".to_owned(),
            confirm_slash_model: true,
            confirm_esc: true,
        },
    );
    runner.confirm_cancel_ready.store(ready, Ordering::SeqCst);
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let cwd = tmp.path().to_string_lossy().into_owned();

    let cancel = CancellationToken::new();

    let s1 = bridge
        .run_turn_with_options(
            "ses-cancel",
            "r1",
            "gemini-4-hydrogen-low",
            &cwd,
            vec![],
            "HANG_FOR_CANCEL",
            AgyTurnOptions {
                mcp_env: None,
                resident: true,
            },
            cancel,
        )
        .await
        .unwrap();
    wait_until(|| bridge.session_conversation_id("ses-cancel").is_some()).await;
    assert!(!bridge.cancel_resident_run_now("ses-cancel", "stale-run"));
    assert!(bridge.cancel_resident_run_now("ses-cancel", "r1"));
    let evs1 = collect_stream(s1).await;
    assert!(evs1.iter().any(|e| matches!(e, Err(ProviderError::Cancelled))));
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
    assert_eq!(bridge.has_resident_process("ses-cancel"), ready, "Cancelling alone is not readiness");
    assert_eq!(bridge.session_conversation_id("ses-cancel").as_deref(), Some("conv-cancel-1"));
    assert!(runner
        .stdin_history
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("\"esc\"")));

    // Next turn resumes the same conversation, opening a fresh PTY if necessary.
    let s2 = bridge
        .run_turn_with_options(
            "ses-cancel",
            "r2",
            "gemini-4-hydrogen-low",
            &cwd,
            vec![],
            "continue after cancel",
            AgyTurnOptions {
                mcp_env: None,
                resident: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let evs2 = collect_stream(s2).await;
    assert_eq!(runner.resident_spawns.load(Ordering::SeqCst), if ready { 1 } else { 2 });
    assert!(evs2.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text.contains("continue after cancel")
    )));
    bridge.close_session("ses-cancel");
    }
}

#[tokio::test]
async fn resident_only_falls_back_before_dispatch() {
    let tmp = TempDir::new("fallbacks");
    let cfg = fast_test_config(&tmp);
    let cwd = tmp.path().to_string_lossy().into_owned();

    // Case 1: PTY startup failure
    let r_fail = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::SpawnError("ConPTY unavailable".to_owned()),
    );
    let b_fail = AgyBridge::with_runner(cfg.clone(), r_fail.clone());
    let evs_fail = collect_stream(
        b_fail
            .run_turn_with_options(
                "ses-fb-1",
                "r1",
                "gemini-4-hydrogen-low",
                &cwd,
                vec![],
                "hello-1",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r_fail.print_spawns.load(Ordering::SeqCst), 1);
    assert!(evs_fail.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Warning { message }) if message.contains("AGY_RESIDENT_FALLBACK")
    )));
    assert!(evs_fail.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "print-fallback:hello-1"
    )));

    // Case 2: Crash after dispatch preserves the PTY-reported ID without replay.
    let r_crash = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::CrashMidTurn {
            conv_id: "conv-crashed-9".to_owned(),
        },
    );
    let b_crash = AgyBridge::with_runner(cfg.clone(), r_crash.clone());
    let evs_crash = collect_stream(
        b_crash
            .run_turn_with_options(
                "ses-fb-2",
                "r1",
                "gemini-4-hydrogen-low",
                &cwd,
                vec![],
                "hello-2",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r_crash.print_spawns.load(Ordering::SeqCst), 0);
    assert_eq!(b_crash.session_conversation_id("ses-fb-2").as_deref(), Some("conv-crashed-9"));
    assert!(!b_crash.has_resident_process("ses-fb-2"));
    assert!(evs_crash.iter().any(|e| matches!(e,
        Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) if backend_checkpoint_ref == "conv-crashed-9"
    )));
    assert_not_replayed(&evs_crash);

    // Case 3: Silence after dispatch is ambiguous, so it closes the PTY without replay.
    let r_stall = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::StallNoTranscript,
    );
    let b_stall = AgyBridge::with_runner(cfg, r_stall.clone());
    let evs_stall = collect_stream(
        b_stall
            .run_turn_with_options(
                "ses-fb-3",
                "r1",
                "gemini-4-hydrogen-low",
                &cwd,
                vec![],
                "hello-3",
                AgyTurnOptions {
                    mcp_env: None,
                    resident: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r_stall.print_spawns.load(Ordering::SeqCst), 0);
    assert!(!b_stall.has_resident_process("ses-fb-3"));
    assert_eq!(b_stall.session_conversation_id("ses-fb-3"), None);
    assert!(!r_stall.killed_pids.lock().unwrap().is_empty());
    assert_not_replayed(&evs_stall);
}

const TEST_MODEL: &str = "gemini-4-hydrogen-low";

async fn resident_turn(bridge: &AgyBridge, tmp: &TempDir, sid: &str, run: &str, model: &str, prompt: &str, cancel: CancellationToken) -> harness_providers::BackendStream {
    bridge.run_turn_with_options(sid, run, model, tmp.path().to_string_lossy(), vec![], prompt,
        AgyTurnOptions { mcp_env: None, resident: true }, cancel).await.unwrap()
}

fn mock_log(runner: &MockResidentRunner, index: usize) -> PathBuf {
    let args = runner.resident_args_log.lock().unwrap();
    PathBuf::from(&args[index].windows(2).find(|w| w[0] == "--log-file").unwrap()[1])
}

#[tokio::test]
async fn resident_binds_identical_prompts_to_their_own_reported_conversation() {
    let tmp = TempDir::new("identity");
    let mut cfg = fast_test_config(&tmp);
    cfg.max_concurrent_turns = 2;
    cfg.transcript_stall_timeout = Duration::from_millis(500);
    let brain = cfg.brain_dir.clone().unwrap();
    let runner = MockResidentRunner::new(brain.clone(), ResidentBehavior::Normal {
        conv_id: "own-a".into(), confirm_slash_model: true, confirm_esc: true,
    });
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    runner.confirm_completion.store(false, Ordering::SeqCst);
    let same = "same initial prompt";
    let a = resident_turn(&bridge, &tmp, "a", "a1", TEST_MODEL, same, CancellationToken::new()).await;
    wait_until(|| transcript_file_path(&brain, "own-a").exists()).await;
    *runner.behavior.lock().unwrap() = ResidentBehavior::Normal {
        conv_id: "own-b".into(), confirm_slash_model: true, confirm_esc: true,
    };
    let b = resident_turn(&bridge, &tmp, "b", "b1", TEST_MODEL, same, CancellationToken::new()).await;
    wait_until(|| transcript_file_path(&brain, "own-b").exists()).await;
    log_completion(Some(&mock_log(&runner, 0)), "own-a");
    log_completion(Some(&mock_log(&runner, 1)), "own-b");
    for (sid, id, stream) in [("a", "own-a", a), ("b", "own-b", b)] {
        let evs = collect_stream(stream).await;
        assert_eq!(bridge.session_conversation_id(sid).as_deref(), Some(id));
        assert_eq!(evs.iter().filter_map(|ev| match ev {
            Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) => Some(backend_checkpoint_ref.as_str()),
            _ => None,
        }).collect::<Vec<_>>(), vec![id]);
        assert!(evs.iter().any(|ev| matches!(ev, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    }
    runner.report_conversation.store(false, Ordering::SeqCst);
    *runner.behavior.lock().unwrap() = ResidentBehavior::Normal {
        conv_id: "unreported-decoy".into(), confirm_slash_model: true, confirm_esc: true,
    };
    let c = collect_stream(resident_turn(&bridge, &tmp, "c", "c1", TEST_MODEL, same, CancellationToken::new()).await).await;
    assert!(transcript_file_path(&brain, "unreported-decoy").exists());
    assert_eq!(bridge.session_conversation_id("c"), None);
    assert!(!c.iter().any(|ev| matches!(ev, Ok(BackendEvent::CheckpointCaptured { .. }))));
    assert_not_replayed(&c);
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resident_done_waits_for_input_readiness_and_unconfirmed_process_is_closed() {
    let tmp = TempDir::new("ready");
    let mut cfg = fast_test_config(&tmp);
    cfg.transcript_stall_timeout = Duration::from_millis(250);
    let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
        conv_id: "conv-ready".into(), confirm_slash_model: true, confirm_esc: true,
    });
    runner.confirm_completion.store(false, Ordering::SeqCst);
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let s = resident_turn(&bridge, &tmp, "s", "r1", TEST_MODEL, "first", CancellationToken::new()).await;
    wait_until(|| transcript_file_path(&runner.brain_dir, "conv-ready").exists()).await;
    let mut collecting = Box::pin(collect_stream(s));
    assert!(tokio::time::timeout(Duration::from_millis(70), &mut collecting).await.is_err());
    std::fs::write(mock_log(&runner, 0).with_extension("screen"),
        b"\x1b[90mesc to cancel\x1b[m\r\n\x1b[90m? for shortcuts\x1b[m\x1b[2A").unwrap();
    assert!(collecting.await.iter().any(|ev| matches!(ev, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(bridge.has_resident_process("s"));
    let s = resident_turn(&bridge, &tmp, "s", "r2", TEST_MODEL, "second", CancellationToken::new()).await;
    let ended = collect_stream(s).await;
    assert!(ended.iter().any(|ev| matches!(ev, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(!ended.iter().any(Result::is_err));
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
    assert!(!bridge.has_resident_process("s"));
    assert_eq!(bridge.session_conversation_id("s").as_deref(), Some("conv-ready"));
}

#[tokio::test]
async fn resident_busy_footer_protects_a_silent_turn_beyond_both_deadlines() {
    let tmp = TempDir::new("busy-silent");
    let mut cfg = fast_test_config(&tmp);
    cfg.transcript_stall_timeout = Duration::from_millis(180);
    cfg.turn_timeout = Duration::from_millis(240);
    let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
        conv_id: "busy-silent".into(), confirm_slash_model: true, confirm_esc: true,
    });
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let s = resident_turn(&bridge, &tmp, "s", "r", TEST_MODEL, "HANG_FOR_CANCEL", CancellationToken::new()).await;
    wait_until(|| bridge.session_conversation_id("s").is_some()).await;
    let screen = mock_log(&runner, 0).with_extension("screen");
    std::fs::write(&screen, b"\x1b[90mesc to cancel\r\x1b[m\x1b[2A").unwrap();
    let mut result = Box::pin(collect_stream(s));
    assert!(tokio::time::timeout(Duration::from_millis(320), &mut result).await.is_err());
    append_transcript_line(&runner.brain_dir, "busy-silent", &json!({
        "step_index": 1, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "content": "completed"
    }));
    use std::io::Write;
    std::fs::OpenOptions::new().append(true).open(screen).unwrap()
        .write_all(b"\x1b[90m? for shortcuts\x1b[m\x1b[2A").unwrap();
    let evs = result.await;
    assert!(evs.iter().any(|ev| matches!(ev, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(!evs.iter().any(Result::is_err));
    assert!(bridge.has_resident_process("s"));
}

#[tokio::test]
async fn resident_cancel_before_model_confirmation_closes_the_pty() {
    let tmp = TempDir::new("model-cancel");
    let mut cfg = fast_test_config(&tmp);
    cfg.model_switch_timeout = Duration::from_secs(1);
    let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
        conv_id: "conv-model-cancel".into(), confirm_slash_model: false, confirm_esc: true,
    });
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    collect_stream(resident_turn(&bridge, &tmp, "s", "r1", TEST_MODEL, "first", CancellationToken::new()).await).await;
    let cancel = CancellationToken::new();
    let s = resident_turn(&bridge, &tmp, "s", "r2", "gemini-4-hydrogen-high", "unsent", cancel.clone()).await;
    wait_until(|| runner.stdin_history.lock().unwrap().iter().any(|l| l.contains("/model gemini-4-hydrogen-high"))).await;
    cancel.cancel();
    assert!(collect_stream(s).await.iter().any(|e| matches!(e, Err(ProviderError::Cancelled))));
    assert!(!bridge.has_resident_process("s"));
    assert!(!runner.stdin_history.lock().unwrap().iter().any(|l| l.contains("unsent")));
    let s = resident_turn(&bridge, &tmp, "s", "r3", TEST_MODEL, "after model cancellation", CancellationToken::new()).await;
    assert!(collect_stream(s).await.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.resident_spawns.load(Ordering::SeqCst), 2);
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resident_disabling_drains_active_turn_and_removes_idle_pty() {
    let tmp = TempDir::new("disable");
    let mut cfg = fast_test_config(&tmp);
    cfg.transcript_stall_timeout = Duration::from_millis(500);
    let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
        conv_id: "conv-disable".into(), confirm_slash_model: true, confirm_esc: true,
    });
    runner.confirm_completion.store(false, Ordering::SeqCst);
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let s = resident_turn(&bridge, &tmp, "s", "r1", TEST_MODEL, "active", CancellationToken::new()).await;
    wait_until(|| bridge.session_conversation_id("s").is_some()).await;
    bridge.set_resident_enabled("s", false);
    assert!(bridge.has_resident_process("s"));
    log_completion(Some(&mock_log(&runner, 0)), "conv-disable");
    assert!(collect_stream(s).await.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(!bridge.has_resident_process("s"));
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
    let s = resident_turn(&bridge, &tmp, "s", "r2", TEST_MODEL, "stale enable option", CancellationToken::new()).await;
    assert!(collect_stream(s).await.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.resident_spawns.load(Ordering::SeqCst), 1);
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 1);
    bridge.set_resident_enabled("s", true);
    runner.confirm_completion.store(true, Ordering::SeqCst);
    let s = resident_turn(&bridge, &tmp, "s", "r3", TEST_MODEL, "enabled", CancellationToken::new()).await;
    assert!(collect_stream(s).await.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(bridge.has_resident_process("s"));
    bridge.set_resident_enabled("s", false);
    assert!(!bridge.has_resident_process("s"));
}

#[tokio::test]
async fn resident_without_a_readable_baseline_falls_back_before_sending() {
    let tmp = TempDir::new("missing-baseline");
    let cfg = fast_test_config(&tmp);
    let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
        conv_id: "conv-baseline".into(), confirm_slash_model: true, confirm_esc: true,
    });
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let first = resident_turn(&bridge, &tmp, "s", "r1", TEST_MODEL, "same prompt", CancellationToken::new()).await;
    assert!(collect_stream(first).await.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    std::fs::remove_file(transcript_file_path(&runner.brain_dir, "conv-baseline")).unwrap();
    let second = resident_turn(&bridge, &tmp, "s", "r2", TEST_MODEL, "same prompt", CancellationToken::new()).await;
    let evs = collect_stream(second).await;
    assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 1);
    assert!(evs.iter().any(|e| matches!(e, Ok(BackendEvent::Warning { message }) if message.contains("transcript baseline"))));
    assert!(!runner.stdin_history.lock().unwrap().iter().any(|line| line.contains("same prompt")));
}

#[tokio::test]
async fn resident_transcript_rewrite_invalidates_the_active_cursor() {
    for replace in [false, true] {
        let tmp = TempDir::new("transcript-rewrite");
        let mut cfg = fast_test_config(&tmp);
        cfg.transcript_stall_timeout = Duration::from_millis(500);
        let runner = MockResidentRunner::new(cfg.brain_dir.clone().unwrap(), ResidentBehavior::Normal {
            conv_id: "conv-rewrite".into(), confirm_slash_model: true, confirm_esc: true,
        });
        runner.confirm_completion.store(false, Ordering::SeqCst);
        let bridge = AgyBridge::with_runner(cfg, runner.clone());
        let mut s = resident_turn(&bridge, &tmp, "s", "r1", TEST_MODEL, "first", CancellationToken::new()).await;
        tokio::time::timeout(Duration::from_secs(3), std::future::poll_fn(|cx| loop {
            match s.as_mut().poll_next(cx) {
                std::task::Poll::Ready(Some(Ok(BackendEvent::Model(ModelEvent::TextDelta { .. })))) => break std::task::Poll::Ready(()),
                std::task::Poll::Ready(Some(_)) => continue,
                std::task::Poll::Ready(None) => panic!("stream closed before first text"),
                std::task::Poll::Pending => break std::task::Poll::Pending,
            }
        })).await.unwrap();
        let transcript = transcript_file_path(&runner.brain_dir, "conv-rewrite");
        if replace {
            let replacement = transcript.with_extension("replacement");
            let mut bytes = std::fs::read(&transcript).unwrap();
            bytes.extend_from_slice(b"{}\n"); // Replacement is larger, so only file identity detects it.
            std::fs::write(&replacement, bytes).unwrap();
            std::fs::rename(replacement, &transcript).unwrap();
        } else {
            std::fs::OpenOptions::new().write(true).open(&transcript).unwrap().set_len(0).unwrap();
        }
        log_completion(Some(&mock_log(&runner, 0)), "conv-rewrite");
        let evs = collect_stream(s).await;
        assert_not_replayed(&evs);
        assert!(evs.iter().any(|event| matches!(event, Err(ProviderError::Transport { message, .. }) if message.contains("cannot locate submitted input"))));
        assert!(!bridge.has_resident_process("s"));
        assert_eq!(bridge.session_conversation_id("s").as_deref(), Some("conv-rewrite"));
        assert_eq!(runner.print_spawns.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn multiple_resident_sessions_have_no_cap_and_shutdown_cleans_all() {
    let tmp = TempDir::new("many");
    let cfg = fast_test_config(&tmp);
    let runner = MockResidentRunner::new(
        cfg.brain_dir.clone().unwrap(),
        ResidentBehavior::Normal {
            conv_id: "conv-base".to_owned(),
            confirm_slash_model: true,
            confirm_esc: true,
        },
    );
    let bridge = AgyBridge::with_runner(cfg.clone(), runner.clone());
    let cwd = tmp.path().to_string_lossy().into_owned();

    for i in 0..5 {
        *runner.behavior.lock().unwrap() = ResidentBehavior::Normal {
            conv_id: format!("conv-many-{i}"),
            confirm_slash_model: true,
            confirm_esc: true,
        };
        let sid = format!("ses-many-{i}");
        let _ = collect_stream(
            bridge
                .run_turn_with_options(
                    &sid,
                    format!("r-{i}"),
                    "gemini-4-hydrogen-low",
                    &cwd,
                    vec![],
                    format!("msg-{i}"),
                    AgyTurnOptions {
                        mcp_env: None,
                        resident: true,
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
    }

    for i in 0..5 {
        assert!(
            bridge.has_resident_process(&format!("ses-many-{i}")),
            "no window cap or idle eviction may drop resident session {i}"
        );
    }

    let cleaned = bridge.shutdown(Duration::from_millis(200)).await;
    assert!(cleaned >= 5);
    for i in 0..5 {
        assert!(!bridge.has_resident_process(&format!("ses-many-{i}")));
    }
}

#[cfg(windows)]
#[derive(Default)]
struct LiveResidentRunner {
    pids: Arc<Mutex<Vec<(u32, u32)>>>,
}

#[cfg(windows)]
impl AgyCommandRunner for LiveResidentRunner {
    fn version(&self, bin: &Path) -> Result<String, ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.version(bin)
    }
    fn usage(&self, bin: &Path) -> Result<String, ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.usage(bin)
    }
    fn mcp_add(&self, bin: &Path, script: &str) -> Result<(), ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.mcp_add(bin, script)
    }
    fn spawn_turn(&self, bin: &Path, args: &[String], cwd: &Path, input: &str, env: &[(String, String)]) -> Result<SpawnedAgyTurn, ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.spawn_turn(bin, args, cwd, input, env)
    }
    fn spawn_resident(&self, script: &Path, bin: &Path, args: &[String], cwd: &Path, screen: Option<&Path>, env: &[(String, String)]) -> Result<SpawnedAgyResident, ProviderError> {
        let child = harness_providers::agy_bridge::SystemAgyCommandRunner.spawn_resident(script, bin, args, cwd, screen, env)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let pids = Arc::clone(&self.pids);
        let host = child.host_pid;
        let mut events = child.events;
        std::thread::spawn(move || {
            while let Some(event) = events.blocking_recv() {
                if let PtyHostEvent::Started { pid } = &event {
                    pids.lock().unwrap().push((host, *pid));
                }
                if tx.send(event).is_err() { break; }
            }
        });
        Ok(SpawnedAgyResident { events: rx, ..child })
    }
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "paid real AGY resident acceptance; run explicitly on Windows"]
async fn resident_live_three_short_turns() {
    resident_live_turns(&["一", "二", "三"], false).await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "paid real AGY resident acceptance; run explicitly on Windows"]
async fn resident_live_five_short_turns_and_long_turn() {
    resident_live_turns(&["一", "二", "三", "四", "五"], true).await;
}

#[cfg(windows)]
async fn resident_live_turns(short_replies: &[&str], exercise_long: bool) {
    let tmp = TempDir::new("live-resident");
    let runner = Arc::new(LiveResidentRunner::default());
    let bridge = AgyBridge::with_runner(AgyBridgeConfig {
        auto_register_mcp: false,
        settings_path: None,
        log_dir: Some(tmp.path().to_owned()),
        ..Default::default()
    }, runner.clone());
    let sid = format!("resident-live-{}", std::process::id());
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let mut ids = Vec::new();
    let mut success = true;
    for (i, text) in short_replies.iter().enumerate() {
        let now = std::time::Instant::now();
        let mut s = bridge.run_turn_with_options(&sid, format!("r{i}"), TEST_MODEL,
            cwd.to_string_lossy(), vec!["Reply with only the requested text. Do not call tools.".into()],
            format!("只回复：{text}"), AgyTurnOptions { resident: true, ..Default::default() },
            CancellationToken::new()).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(75), async {
            let mut first = None;
            let mut finished = false;
            let mut usage = None;
            while let Some(ev) = std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await {
                match ev {
                    Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if !text.is_empty() => { first.get_or_insert(now.elapsed()); }
                    Ok(BackendEvent::Model(ModelEvent::Usage { usage: u })) => usage = Some((u.input_tokens, u.output_tokens, u.cache_read_tokens)),
                    Ok(BackendEvent::Model(ModelEvent::Finished { .. })) => finished = true,
                    Err(e) => eprintln!("turn {} error: {e}", i+1),
                    _ => {}
                }
            }
            (first, finished, usage)
        }).await.unwrap();
        let screen = std::fs::read_dir(tmp.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.ends_with(".screen"));
        let pids = runner.pids.lock().unwrap().clone();
        eprintln!("turn {} first={:?} elapsed={:?} finished={} usage={:?} resident={screen:?} (host,agy)={pids:?}", i+1, result.0, now.elapsed(), result.1, result.2);
        success &= result.1 && bridge.has_resident_process(&sid);
        ids.push(screen);
    }
    assert!(success);
    assert!(ids[0].is_some() && ids.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(runner.pids.lock().unwrap().len(), 1);

    if !exercise_long {
        let log = tmp.path().join(ids[0].as_ref().unwrap()).with_extension("log");
        let stream = bridge.run_turn_with_options(&sid, "cancel-live", TEST_MODEL, cwd.to_string_lossy(),
            vec!["Reply with only the requested text. Do not call tools.".into()],
            "逐个输出 1 到 300，用逗号分隔。", AgyTurnOptions { resident: true, ..Default::default() },
            CancellationToken::new()).await.unwrap();
        wait_until(|| std::fs::read_to_string(&log).is_ok_and(|contents| contents.matches("SEND_USER_CASCADE_MESSAGE_LATENCY").count() > short_replies.len())).await;
        let stop = std::time::Instant::now();
        assert!(bridge.cancel_resident_run_now(&sid, "cancel-live"));
        let evs = collect_stream(stream).await;
        let esc_seen = std::fs::read_to_string(&log).is_ok_and(|contents| contents.contains("Cancelling in-progress response"));
        eprintln!("stop elapsed={:?} retained={} esc_log={esc_seen}", stop.elapsed(), bridge.has_resident_process(&sid));
        bridge.close_session(&sid);
        assert!(evs.iter().any(|e| matches!(e, Err(ProviderError::Cancelled))));
        assert!(esc_seen, "real AGY should acknowledge Esc before it finishes");
        return;
    }

    let cid = bridge.session_conversation_id(&sid).unwrap();
    let brain = harness_providers::agy_bridge::default_brain_dir().unwrap();
    let offset = harness_providers::agy_bridge::read_transcript_steps(&brain, &cid).len();
    let now = std::time::Instant::now();
    let mut stream = bridge.run_turn_with_options(&sid, "long-live", TEST_MODEL, cwd.to_string_lossy(),
        vec!["Reply with only the requested text. Do not call tools.".into()],
        "从1数到2000，每个数字一行", AgyTurnOptions { resident: true, ..Default::default() },
        CancellationToken::new()).await.unwrap();
    let mut sample = tokio::time::interval(Duration::from_millis(200));
    let mut statuses = std::collections::BTreeSet::new();
    let mut first = None;
    let mut text_deltas = 0;
    let mut reasoning_deltas = 0;
    let mut output = String::new();
    let mut finished = false;
    tokio::time::timeout(Duration::from_secs(240), async {
        loop {
            tokio::select! {
                _ = sample.tick() => {
                    for step in harness_providers::agy_bridge::read_transcript_steps(&brain, &cid).into_iter().skip(offset) {
                        if step["source"] == "MODEL" {
                            statuses.insert(format!("{}:{}",step["type"],step["status"]));
                        }
                    }
                }
                event = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => match event {
                    Some(Ok(BackendEvent::Model(ModelEvent::TextDelta { text }))) => { first.get_or_insert(now.elapsed()); text_deltas += 1; output.push_str(&text); }
                    Some(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { .. }))) => reasoning_deltas += 1,
                    Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. }))) => finished = true,
                    Some(Err(e)) => panic!("long live turn failed: {e}"),
                    Some(_) => {},
                    None => break,
                }
            }
        }
    }).await.unwrap();
    eprintln!("long first={first:?} elapsed={:?} finished={finished} text_deltas={text_deltas} reasoning_deltas={reasoning_deltas} statuses={statuses:?} length={} last={:?} (host,agy)={:?}", now.elapsed(), output.len(), output.lines().last(), runner.pids.lock().unwrap());
    bridge.close_session(&sid);
    assert!(finished && !output.is_empty());
    assert_eq!(runner.pids.lock().unwrap().len(), 1);
}
