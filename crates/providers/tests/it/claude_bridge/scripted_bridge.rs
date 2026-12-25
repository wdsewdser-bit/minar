//! A Claude bridge without a process: a closure answers what the host sends.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context;

use futures_core::Stream;
use harness_providers::claude_bridge::{
    ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeMcpSessionEnv, ClaudeTurnOptions, SpawnedClaudeBridge,
};
use harness_types::{BackendEvent, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/claude/fixtures").join(rel)
}

pub(super) fn read_fixture(rel: &str) -> String {
    std::fs::read_to_string(fixture_path(rel)).expect("read claude fixture")
}

pub(super) async fn next_item<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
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

pub(super) struct ScriptedBridge {
    pub(super) recorded_rpcs: Arc<Mutex<Vec<Value>>>,
    pub(super) spawn_env: Mutex<Vec<Vec<(String, String)>>>,
    handler: HandlerFn,
    fail_spawn: Option<String>,
    pub(super) killed: Arc<AtomicBool>,
    pub(super) stdout_control: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
}

impl ScriptedBridge {
    pub(super) fn new(handler: HandlerFn) -> Self {
        Self {
            recorded_rpcs: Arc::new(Mutex::new(Vec::new())),
            spawn_env: Mutex::new(Vec::new()),
            handler,
            fail_spawn: None,
            killed: Arc::new(AtomicBool::new(false)),
            stdout_control: Mutex::new(None),
        }
    }

    pub(super) fn failing(msg: &str) -> Self {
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

impl ClaudeBridgeRunner for ScriptedBridge {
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

/// A turn that starts again after the answer `anchor` and carries the summary of what came later.
pub(super) fn rewind_to(anchor: &str, summary: &str) -> ClaudeTurnOptions {
    let mut options = ClaudeTurnOptions::with_thinking(ThinkingLevel::Low);
    options.resume_session_at = Some(anchor.to_owned());
    options.system_squash = Some(summary.to_owned());
    options
}

// W13b review regressions: all offline; null in the mock stream means stdout EOF.
pub(super) fn answer_init(req: &Value, emit: &dyn Fn(Value)) {
    emit(json!({"type":"response", "id":req["id"], "ok":true, "result": {
        "state":"Idle", "preferred_transport":"sdk",
        "selfcheck": { "sdk":{"available":true,"resume_session_at_supported":true},
            "cli":{"available":false}, "rewind_available":true,
            "preferred_transport":"sdk", "can_tail_strip_thinking":true, "warnings":[] }
    }}));
}

pub(super) fn accept(req: &Value, emit: &dyn Fn(Value)) {
    emit(json!({"type":"response","id":req["id"],"ok":true,"result":{"accepted":true}}));
}

pub(super) fn finish_turn(emit: &dyn Fn(Value), anchor: &str) {
    emit(json!({"type":"event","event":"stream_message","data": {
        "type":"assistant","session_id":"cs-regression","uuid":anchor,
        "message":{"content":[{"type":"text","text":"done"}]}
    }}));
    emit(json!({"type":"event","event":"turn_completed","data": {
        "session_id":"cs-regression","safe_rewind_anchor":anchor,"is_error":false
    }}));
    emit(json!({"type":"event","event":"state_changed","data":{"to":"Idle"}}));
}

pub(super) fn write_rewind_transcript(path: &Path, native: &str, anchor: &str) {
    let entry = json!({"type":"assistant","sessionId":native,"uuid":anchor,
        "message":{"content":[{"type":"text","text":"fixture"}]}});
    std::fs::write(path, format!("{entry}\n")).unwrap();
}

pub(super) fn bridge_config() -> ClaudeBridgeConfig {
    ClaudeBridgeConfig {
        bridge_script: Some(PathBuf::from("fake_main.mjs")),
        // Only catches a hang. A test that waits for this limit sets a short one.
        rpc_timeout: std::time::Duration::from_secs(30),
        shutdown_timeout: std::time::Duration::from_millis(10),
        turn_timeout: std::time::Duration::from_secs(20),
        auto_strip_tail_on_idle: false,
        ..ClaudeBridgeConfig::default()
    }
}

pub(super) fn options_with_tools(slot: Arc<Mutex<Option<CancellationToken>>>) -> ClaudeTurnOptions {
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

pub(super) async fn drain(mut stream: harness_providers::BackendStream) -> Vec<Result<BackendEvent, ProviderError>> {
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

/// Polls for something that a background thread does.
pub(super) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// Like the keeper, which can hand a running process to another server.
pub struct HotRunner(pub ScriptedBridge);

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
