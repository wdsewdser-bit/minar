//! The AGY backend with a mocked command line: the fixture. The tests are in the submodules.

use super::test_support::{command, Fixture};
use super::*;
use harness_providers::{AgyBridge, AgyBridgeConfig, AgyCommandRunner, SpawnedAgyTurn};
use std::collections::VecDeque;

mod agent_file;
mod children;
mod conversation;
mod deploy;
mod gateway;
mod rewind;
mod team;
mod windows;

struct AgyScript {
    lines: Vec<String>,
    hold: Duration,
}

/// A stand-in for the AGY process: it plays a script of stream-json, can run for long, and counts how often it is
/// killed.
pub(super) struct AgyMock {
    scripts: Mutex<VecDeque<AgyScript>>,
    calls: Mutex<Vec<String>>,
    pub(super) stdin: Mutex<Vec<String>>,
    pub(super) env: Mutex<Vec<HashMap<String, String>>>,
    started: Mutex<Vec<StartedProcess>>,
    killed: Arc<std::sync::atomic::AtomicUsize>,
}

/// For a test that decides what a process says next.
struct StartedProcess {
    stdout: tokio::sync::mpsc::WeakUnboundedSender<String>,
    ended: Arc<AtomicBool>,
}

impl AgyMock {
    pub(super) fn new() -> Self {
        Self {
            scripts: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            stdin: Mutex::new(Vec::new()),
            env: Mutex::new(Vec::new()),
            started: Mutex::new(Vec::new()),
            killed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub(super) fn push(&self, lines: Vec<String>, hold: Duration) {
        self.scripts.lock().unwrap().push_back(AgyScript { lines, hold });
    }

    /// The `process`th process, which still runs, says one more line.
    fn says(&self, process: usize, line: String) {
        let stdout = self.started.lock().unwrap()[process].stdout.upgrade().expect("the process runs");
        stdout.send(line).unwrap();
    }

    /// The `process`th process says its last line and exits.
    pub(super) fn ends_with(&self, process: usize, line: String) {
        self.says(process, line);
        self.started.lock().unwrap()[process].ended.store(true, Ordering::Release);
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn killed_count(&self) -> usize {
        self.killed.load(Ordering::SeqCst)
    }

    pub(super) fn last_argv(&self) -> String {
        self.calls.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

pub(super) fn agy_init_line(conv: &str) -> String {
    format!(r#"{{"event":"init","conversation_id":"{conv}"}}"#)
}

pub(super) fn agy_result_line(conv: &str, text: &str) -> String {
    format!(
        r#"{{"event":"result","result":{{"conversation_id":"{conv}","status":"SUCCESS","response":"{text}","usage":{{"input_tokens":11,"output_tokens":3,"thinking_tokens":1}}}}}}"#
    )
}

impl AgyCommandRunner for AgyMock {
    fn version(&self, _agy_bin: &Path) -> std::result::Result<String, ProviderError> {
        Ok("1.5.9-mock".to_owned())
    }

    fn usage(&self, _agy_bin: &Path) -> std::result::Result<String, ProviderError> {
        Ok(json!({
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{
                            "id": "gemini-5h",
                            "name": "Five Hour Limit Remaining",
                            "window": "5h",
                            "remaining_fraction": 0.9,
                            "reset_time": "2099-01-01T00:00:00Z"
                        }]
                    }]
                }
            }
        })
        .to_string())
    }

    fn mcp_add(&self, _agy_bin: &Path, _script_path: &str) -> std::result::Result<(), ProviderError> {
        Ok(())
    }

    fn spawn_turn(
        &self,
        _agy_bin: &Path,
        args: &[String],
        _cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> std::result::Result<SpawnedAgyTurn, ProviderError> {
        self.calls.lock().unwrap().push(args.join(" "));
        self.stdin.lock().unwrap().push(stdin_payload.to_owned());
        self.env.lock().unwrap().push(env_vars.iter().cloned().collect());
        let script =
            self.scripts.lock().unwrap().pop_front().unwrap_or(AgyScript { lines: Vec::new(), hold: Duration::ZERO });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let killed = Arc::new(AtomicBool::new(false));
        let killed_script = Arc::clone(&killed);
        let killed_wait = Arc::clone(&killed);
        let killed_hook = Arc::clone(&killed);
        let kill_counter = Arc::clone(&self.killed);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ended = Arc::new(AtomicBool::new(false));
        let started = StartedProcess { stdout: tx.downgrade(), ended: Arc::clone(&ended) };
        self.started.lock().unwrap().push(started);
        std::thread::spawn(move || {
            for line in script.lines {
                if killed_script.load(Ordering::Acquire) {
                    break;
                }
                let _ = tx.send(line);
            }
            let start = std::time::Instant::now();
            let stops = || killed_script.load(Ordering::Acquire) || ended.load(Ordering::Acquire);
            while start.elapsed() < script.hold && !stops() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = done_tx.send(());
        });
        let wait_handle = std::thread::spawn(move || {
            let _ = done_rx.recv();
            Some(if killed_wait.load(Ordering::Acquire) { 1 } else { 0 })
        });
        let stderr_handle = std::thread::spawn(String::new);
        Ok(SpawnedAgyTurn {
            pid: 4242,
            stdout_lines: rx,
            stderr_handle,
            wait_handle,
            kill_fn: Box::new(move |_pid| {
                kill_counter.fetch_add(1, Ordering::SeqCst);
                killed_hook.store(true, Ordering::Release);
            }),
        })
    }
}

struct NoopTools;

impl ToolRunner for NoopTools {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        Box::pin(async { ToolExecResult::ok_readonly("ok") })
    }
}

pub(super) fn install_agy(registry: &ProviderRegistry, mock: Arc<AgyMock>) -> Arc<AgyBridge> {
    let cfg = AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, ..AgyBridgeConfig::default() };
    let bridge = Arc::new(AgyBridge::with_runner(cfg, mock));
    registry.set_agy_bridge(Arc::clone(&bridge));
    registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: String::new(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    bridge
}

/// The tool runner of a parent session that approves everything and may dispatch children.
fn parent_runner(f: &Fixture, sid: &str) -> SessionToolRunner {
    let mut runner = SessionToolRunner::new(
        sid.to_owned(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::default())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    runner
}

pub(super) fn register_mcp(registry: &ProviderRegistry, sid: &str) {
    registry.bridge_mcp().register_session(sid, PathBuf::from("."), Arc::new(NoopTools)).unwrap();
}

/// Calls a tool the way the MCP server of a process does that was started with this environment.
pub(super) async fn call_tool(env: &HashMap<String, String>, tool: &str, arguments: Value) -> Value {
    ask_server(env, "POST", json!({"name": tool, "arguments": arguments}).to_string()).await
}

/// The tools that the MCP server of such a process offers its model.
async fn listed_tools(env: &HashMap<String, String>) -> Vec<Value> {
    ask_server(env, "GET", String::new()).await["tools"].as_array().unwrap().clone()
}

async fn ask_server(env: &HashMap<String, String>, method: &str, body: String) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = env["HARNESS_MCP_ENDPOINT"].trim_start_matches("http://").trim_end_matches("/mcp/tool");
    let head = [
        format!("{method} /mcp/tool HTTP/1.1"),
        format!("Host: {address}"),
        "Content-Type: application/json".to_owned(),
        format!("X-Harness-Mcp-Token: {}", env["HARNESS_MCP_TOKEN"]),
        format!("X-Harness-Mcp-Catalog: {}", env["HARNESS_MCP_CATALOG"]),
        format!("Content-Length: {}", body.len()),
        "Connection: close\r\n\r\n".to_owned(),
    ];
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all((head.join("\r\n") + &body).as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    let (_, body) = reply.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap_or_else(|error| panic!("{error}: {reply}"))
}

pub(super) fn user_message(text: &str) -> Message {
    Message {
        id: harness_types::ids::MessageId::new("m-user"),
        seq: 1,
        role: Role::User,
        blocks: vec![Block::Text { text: text.to_owned() }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId::new("dev") },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

/// Raw run_step bypasses the actor, which would otherwise close each run.
fn finish_raw_run(f: &Fixture, sid: &str, run: &str) {
    commit_event(
        &f.service.dispatcher,
        sid,
        "run.finished",
        Some(run),
        json!({"run_id":run,"status":"succeeded","reason":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
}

async fn run_agy_step(registry: &ProviderRegistry, sid: &str, run_id: &str) -> Vec<ModelEvent> {
    let request = PreparedRequest {
        session_id: SessionId::new(sid),
        run_id: RunId::new(run_id),
        step_id: StepId::new(format!("{run_id}-step")),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen-low".to_owned(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: Vec::new(),
        messages: vec![user_message("hello")],
        tools_schema: json!([]),
        max_output_tokens: 256,
    };
    let mut stream = registry.run_step(request, CancellationToken::new()).await.expect("run_step");
    let mut events = Vec::new();
    while let Some(ev) = stream.next().await {
        events.push(ev.expect("stream event"));
    }
    events
}

pub(super) async fn create_agy_session(f: &Fixture) -> String {
    f.service
        .session_create(
            &f.admin,
            command("agy-session", json!({"workspace_id": "isolated", "explicit_model": "agy/gemini-4-hydrogen-low"})),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}
