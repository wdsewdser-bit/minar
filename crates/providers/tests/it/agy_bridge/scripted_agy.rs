//! An `agy` without a process: it plays back prepared output.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context;
use std::time::{Duration, Instant};

use futures_core::Stream;
use harness_providers::agy_bridge::{AgyBridge, AgyBridgeConfig, AgyCommandRunner, AgyMcpSessionEnv, SpawnedAgyTurn};
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::support::temp_dir::TempDir;

pub fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/agy/fixtures").join(rel)
}

pub fn read_fixture(rel: &str) -> String {
    std::fs::read_to_string(fixture_path(rel)).expect("read fixture")
}

pub async fn next_item<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx: &mut Context<'_>| Pin::new(&mut *s).poll_next(cx)).await
}

// ── Mock AgyCommandRunner for Steer/Cancel, Grace Period, Interrupted & 429 ──

pub struct ScriptedSpawn {
    pub(super) lines: Vec<String>,
    pub(super) delay_between_lines: Duration,
    pub(super) hold_open_after_lines: bool,
    pub(super) finish_tool_after: Option<(Duration, String)>,
    pub(super) exit_code: Option<i32>,
    pub(super) stderr: String,
}

impl ScriptedSpawn {
    /// Prints these lines and exits with this code.
    pub fn exits(lines: &[&str], exit_code: i32) -> Self {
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
    pub fn hangs(lines: &[&str]) -> Self {
        Self { hold_open_after_lines: true, ..Self::exits(lines, 0) }
    }
}

/// Something to do at the next such moment, once.
pub type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

pub fn run_hook(hook: &Hook) {
    let next = hook.lock().unwrap().take();
    if let Some(run) = next {
        run();
    }
}

#[derive(Clone)]
pub struct RecordedCall {
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
    pub stdin_payload: String,
}

pub struct ScriptedAgy {
    /// How often the program was asked for its version: each time starts a process.
    pub(super) versions_asked: AtomicUsize,
    pub(super) usage_responses: Mutex<VecDeque<String>>,
    pub(super) spawns: Mutex<VecDeque<ScriptedSpawn>>,
    pub(super) recorded_calls: Mutex<Vec<RecordedCall>>,
    pub(super) kill_count: Arc<AtomicUsize>,
    pub(super) before_start: Hook,
    pub(super) before_usage: Hook,
    pub(super) before_kill: Arc<Hook>,
}

impl ScriptedAgy {
    pub fn new() -> Self {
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

impl AgyCommandRunner for ScriptedAgy {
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

/// An environment with both ways to stop the tools of a turn: the token of a subagent and the one the bridge hands out.
pub fn mcp_with_tool_tokens() -> (AgyMcpSessionEnv, CancellationToken, Arc<Mutex<CancellationToken>>) {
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
pub async fn rest<S: Stream + Unpin>(stream: &mut S) -> Vec<S::Item> {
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

pub async fn until(what: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing happened");
}

pub fn bridge_in(tmp: &TempDir, runner: &Arc<ScriptedAgy>, config: AgyBridgeConfig) -> AgyBridge {
    let config = AgyBridgeConfig { agents_dir: Some(tmp.join("agents")), auto_register_mcp: false, ..config };
    AgyBridge::with_runner(config, runner.clone())
}

pub async fn start(
    bridge: &AgyBridge,
    tmp: &TempDir,
    mcp: Option<AgyMcpSessionEnv>,
    cancel: &CancellationToken,
) -> harness_providers::BackendStream {
    let cwd = tmp.to_string_lossy().into_owned();
    bridge.run_turn("s", "run", "gemini-4-hydrogen-low", cwd, vec![], "go", mcp, cancel.clone()).await.unwrap()
}

/// A tool step that asks for a rate limited page is not a rate limit of the model.
pub const TOOL_RUNS: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"bash"}}"#;

pub const TOOL_WAS_RATE_LIMITED: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"ERROR","step_type":"tool","tool_name":"bash","tool_info":{"error":{"message":"HTTP 429 Too Many Requests"}}}}"#;

pub const RATE_LIMITED: &str =
    r#"{"event":"result","result":{"conversation_id":"c","status":"ERROR","error":"429 RESOURCE_EXHAUSTED"}}"#;

pub const TOOL_IS_DONE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"tool","tool_name":"bash"}}"#;

pub const ANSWERED: &str =
    r#"{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"This is the answer."}}"#;

pub fn is_tool_call(event: &Option<Result<BackendEvent, ProviderError>>) -> bool {
    matches!(event, Some(Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))))
}
