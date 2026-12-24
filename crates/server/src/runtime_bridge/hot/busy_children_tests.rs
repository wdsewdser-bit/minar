//! A hot switch while two Claude children run one command after the other, so that one always runs.
//!
//! Bridge, park gate and MCP adapter are the real ones. Only the model is a script, see the fixture
//! `hot-busy-bridge.mjs`, and [`KeptBridges`] plays the keeper.

use super::*;
use crate::runtime_bridge::w11_review_tests::{command, Fixture};
use harness_providers::claude_bridge::{ClaudeBridgeRunner, SpawnedClaudeBridge, SystemClaudeBridgeRunner};
use harness_providers::ClaudeBridgeConfig;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;
use std::sync::Condvar;

const DEPLOY: u64 = 81;

/// Bridge processes that outlive a brain. After the fence marker nobody gets more output until the next
/// brain attaches or the bridge is released.
#[derive(Default)]
struct KeptBridges(Mutex<HashMap<String, Kept>>);

#[derive(Clone)]
struct Kept {
    output: Arc<Output>,
    input: SharedInput,
    kill: Arc<dyn Fn() + Send + Sync>,
}

type SharedInput = Arc<Mutex<Box<dyn Write + Send>>>;

#[derive(Default)]
struct Output {
    state: Mutex<OutputState>,
    changed: Condvar,
}

#[derive(Default)]
struct OutputState {
    ready: VecDeque<u8>,
    /// Lines after the fence marker, while it is closed.
    behind_fence: Option<Vec<u8>>,
    ended: bool,
    /// Only the newest reader gets bytes, an older one sees the end of the stream.
    reader: usize,
}

impl Output {
    fn pump(&self, stdout: Box<dyn Read + Send>) {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(mut line) = line else { break };
            line.push(b'\n');
            let fence = line.starts_with(br#"{"type":"event","event":"hot_fence""#);
            let mut state = self.state.lock().unwrap();
            match &mut state.behind_fence {
                Some(held) => held.extend(line),
                None => state.ready.extend(line),
            }
            if fence {
                state.behind_fence.get_or_insert_default();
            }
            self.changed.notify_all();
        }
        self.state.lock().unwrap().ended = true;
        self.changed.notify_all();
    }

    fn open(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(held) = state.behind_fence.take() {
            state.ready.extend(held);
        }
        self.changed.notify_all();
    }

    fn attach(self: &Arc<Self>) -> OutputReader {
        let mut state = self.state.lock().unwrap();
        state.reader += 1;
        self.changed.notify_all();
        OutputReader { output: self.clone(), generation: state.reader }
    }
}

struct OutputReader {
    output: Arc<Output>,
    generation: usize,
}

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut state = self.output.state.lock().unwrap();
        while state.reader == self.generation && state.ready.is_empty() && !state.ended {
            state = self.output.changed.wait(state).unwrap();
        }
        if state.reader != self.generation {
            return Ok(0);
        }
        state.ready.read(buf)
    }
}

struct Input(Kept);

impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // A brain that gives the switch up releases its turns itself.
        if buf.windows(16).any(|part| part == br#""op":"hot_releas"#) {
            self.0.output.open();
        }
        self.0.input.lock().unwrap().write_all(buf).map(|()| buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.input.lock().unwrap().flush()
    }
}

impl Kept {
    fn connect(&self) -> SpawnedClaudeBridge {
        SpawnedClaudeBridge {
            stdin: Box::new(Input(self.clone())),
            stdout: Box::new(self.output.attach()),
            kill: self.kill.clone(),
        }
    }
}

impl ClaudeBridgeRunner for KeptBridges {
    fn supports_hot_attach(&self) -> bool {
        true
    }
    fn spawn_session(
        &self,
        session: &str,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        let process = SystemClaudeBridgeRunner.spawn(node, script, cwd, env)?;
        let output = Arc::new(Output::default());
        let pump = output.clone();
        std::thread::spawn(move || pump.pump(process.stdout));
        let kept = Kept { output, input: Arc::new(Mutex::new(process.stdin)), kill: process.kill };
        self.0.lock().unwrap().insert(session.to_owned(), kept.clone());
        Ok(kept.connect())
    }
    fn attach_session(&self, session: &str) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        let kept = self.0.lock().unwrap().get(session).cloned();
        kept.map(|kept| kept.connect())
            .ok_or_else(|| ProviderError::Protocol { message: format!("no kept bridge for {session}") })
    }
    fn spawn(
        &self,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        SystemClaudeBridgeRunner.spawn(node, script, cwd, env)
    }
}

impl KeptBridges {
    /// What the keeper sends to every bridge once the next brain has taken over.
    fn release_all(&self) {
        for kept in self.0.lock().unwrap().values() {
            kept.output.open();
            let release = json!({"id":"keeper-release", "op":"hot_release", "params":{"deploy_id":DEPLOY}});
            writeln!(kept.input.lock().unwrap(), "{release}").unwrap();
        }
    }
}

/// The status pipe of the keeper, where a waiting MCP adapter asks for the verdict.
struct Verdict {
    process: std::process::Child,
    file: PathBuf,
}

impl Verdict {
    fn start(dir: &Path) -> (Self, String) {
        let file = dir.join("verdict.txt");
        std::fs::write(&file, "queued").unwrap();
        #[cfg(windows)]
        let pipe = format!(r"\\.\pipe\minar-hot-busy{}", dir.file_name().unwrap().to_string_lossy());
        #[cfg(not(windows))]
        let pipe = dir.join("keeper.sock").to_string_lossy().into_owned();
        let mut process = harness_process::command("node")
            .arg(fixture_script())
            .args(["verdict", &pipe])
            .arg(&file)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(process.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "listening");
        (Self { process, file }, pipe)
    }
    fn set(&self, verdict: &str) {
        std::fs::write(&self.file, verdict).unwrap();
    }
}

impl Drop for Verdict {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hot-busy-bridge.mjs")
}

struct Busy {
    f: Fixture,
    kept: Arc<KeptBridges>,
    verdict: Verdict,
    pipe: String,
    parent: String,
    workspace: PathBuf,
}

impl Busy {
    async fn start() -> Self {
        let f = Fixture::new();
        let workspace = f._dir.path().join("data/workspaces/isolated");
        std::fs::create_dir_all(&workspace).unwrap();
        let kept = Arc::new(KeptBridges::default());
        let (verdict, pipe) = Verdict::start(f._dir.path());
        Self::configure(&f, &f.service.registry, &kept, &pipe);
        for tier in ["low", "med"] {
            let primary = json!({"provider_id":"busy", "model_id":"claude-low", "default_thinking":"off"});
            let binding = json!({"scope":"machine", "tier":tier, "primary":primary});
            f.service.tier_set(&f.admin, command(&format!("busy-{tier}"), binding)).await.unwrap();
        }
        let settings = json!({"workspace_id":"isolated", "baseline_tier":"low", "policy_id":"auto_approve",
            "features_override":{"enable_prefetch":false, "enable_rationale":false}});
        let created = f.service.session_create(&f.admin, command("busy-session", settings)).unwrap();
        let parent = created["session_id"].as_str().unwrap().to_owned();
        let text = json!({"session_id":parent, "skip_prefetch":true, "content":[{"type":"text","text":"DISPATCH"}]});
        f.service.turn_send(&f.admin, command("busy-dispatch", text)).await.unwrap();
        let busy = Self { f, kept, verdict, pipe, parent, workspace };
        busy.until("both children run commands", || busy.finished("A") >= 2 && busy.finished("B") >= 2).await;
        busy
    }

    fn configure(f: &Fixture, registry: &ProviderRegistry, kept: &Arc<KeptBridges>, pipe: &str) {
        let config = ClaudeBridgeConfig {
            bridge_script: Some(fixture_script()),
            claude_config_dir: Some(f._dir.path().join("claude-home")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        };
        registry.set_claude_bridge(Arc::new(ClaudeBridge::with_runner(config, kept.clone())));
        registry.agy_mcp().set_hot_keeper_endpoint(pipe.to_owned());
        registry.register(ProviderEntry {
            id: "busy".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://fixture".into(),
            models: vec!["claude-low".into()],
            has_key: true,
            provider: None,
        });
    }

    async fn until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let waited = tokio::time::timeout(Duration::from_secs(30), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        if waited.await.is_err() {
            let runs = self.f.events(&self.parent, "run.finished");
            panic!("timed out: {what}; A {:?}, B {:?}, parent runs {runs:?}", self.log("A"), self.log("B"));
        }
    }

    /// The commands of one child that ended, in their order.
    fn log(&self, child: &str) -> Vec<usize> {
        let text = std::fs::read_to_string(self.workspace.join(format!("log-{child}.txt"))).unwrap_or_default();
        text.lines().map(|line| line.parse().unwrap()).collect()
    }
    fn finished(&self, child: &str) -> usize {
        self.log(child).len()
    }
    fn started(&self, child: &str) -> usize {
        (1..).take_while(|n| self.workspace.join(format!("start-{child}-{n}")).exists()).count()
    }

    /// Drain the old brain, and run `during` at the same time.
    async fn fence(&self, during: impl std::future::Future<Output = ()>) -> Vec<u8> {
        let ingress = crate::HotWriteGate::default();
        let fence = self.f.service.hot_fence_manifest(DEPLOY, &ingress);
        let (manifest, ()) = tokio::join!(tokio::time::timeout(Duration::from_secs(30), fence), during);
        let manifest = manifest.expect("the drain finds a moment to switch").unwrap();
        let packed: Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(packed["turns"].as_array().unwrap().len(), 2, "both children are handed over");
        manifest
    }

    /// Let a new brain take the children over, and wait until both go on there.
    async fn take_over(&self, manifest: &[u8]) {
        let old = &self.f.service;
        let before = (self.finished("A"), self.finished("B"));
        old.hot_commit_detach(DEPLOY, manifest).await.unwrap();
        // The old process would be gone by now. Here it still shuts down, and must not wait for these children.
        old.registry.subagent_runs.lock().unwrap().values().for_each(|run| run.done.cancel());
        let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
        Self::configure(&self.f, &registry, &self.kept, &self.pipe);
        let bindings = old.default_bindings.lock().unwrap().clone();
        let new = Arc::new(RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings));
        self.f.restarts.lock().unwrap().push(new.clone());
        new.hot_bind_manifest(manifest).await.unwrap();
        new.hot_attach_after_go(manifest).await.unwrap();
        self.verdict.set("switched");
        self.kept.release_all();
        new.hot_resume_native(DEPLOY, None, Some("[部署 81] 已切换到 next。")).await.unwrap();
        self.until("both children go on", || self.finished("A") > before.0 && self.finished("B") > before.1).await;
    }

    /// Let both children end. Every command ran once, and its child has read the result.
    async fn assert_nothing_lost(&self) {
        std::fs::write(self.workspace.join("stop"), "").unwrap();
        let output = |child: &str| {
            let mark = format!("RESULTS_{child}:");
            let cards = self.f.events(&self.parent, "input.enqueued").into_iter().map(|card| card.to_string());
            let text = cards.into_iter().find(|text| text.contains(&mark))?;
            let from = text.find(&mark)? + mark.len();
            Some(text[from..].split(';').next()?.to_owned())
        };
        self.until("both results reach the parent", || output("A").is_some() && output("B").is_some()).await;
        for child in ["A", "B"] {
            let (log, read) = (self.log(child), output(child).unwrap());
            assert_eq!(log, (1..=log.len()).collect::<Vec<_>>(), "commands of {child} that ran; it read {read}");
            assert_eq!(read, log.iter().map(usize::to_string).collect::<Vec<_>>().join(","), "results of {child}");
        }
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_goes_through_while_two_children_are_always_running_a_command() {
    let busy = Busy::start().await;
    let manifest = busy.fence(async {}).await;
    busy.take_over(&manifest).await;
    busy.assert_nothing_lost().await;
}

/// The model of A was still thinking when the drain began. The first command of its next batch is held, and
/// the SDK does not even send the second one, so both are open tools that no brain has started.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_goes_through_when_a_held_child_sends_its_next_batch() {
    let busy = Busy::start().await;
    let think = busy.workspace.join("think-A");
    std::fs::write(&think, "").unwrap();
    busy.until("A thinks", || busy.workspace.join("thinking-A").exists()).await;
    let started = busy.started("A");
    let mcp = busy.f.service.registry.agy_mcp();
    let manifest = busy
        .fence(async {
            busy.until("both children are held", || mcp.hot_blocked_sessions() == 2).await;
            std::fs::remove_file(&think).unwrap();
        })
        .await;
    assert_eq!(busy.started("A"), started, "the old brain does not start the batch");
    busy.take_over(&manifest).await;
    busy.assert_nothing_lost().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_holds_the_next_commands_and_lets_them_run_when_it_is_given_up() {
    let busy = Busy::start().await;
    let old = &busy.f.service;
    let mcp = old.registry.agy_mcp();
    for round in 0..2 {
        busy.verdict.set("queued");
        let ingress = crate::HotWriteGate::default();
        let fence = old.hot_fence_manifest(DEPLOY + round, &ingress);
        if round == 0 {
            // The keeper gives up while the last commands still run.
            tokio::select! {
                done = fence => panic!("a command is still running: {done:?}"),
                () = busy.until("both children are held", || mcp.hot_blocked_sessions() == 2) => {}
            }
        } else {
            tokio::time::timeout(Duration::from_secs(30), fence).await.unwrap().unwrap();
        }
        busy.until("the last commands end", || mcp.hot_requests_pending() == 0).await;
        let started = (busy.started("A"), busy.started("B"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((busy.started("A"), busy.started("B")), started, "no command starts during the drain");
        old.hot_abort(DEPLOY + round, None, "").await.unwrap();
        busy.verdict.set("not_switched");
        busy.until("both children go on", || busy.started("A") > started.0 + 1 && busy.started("B") > started.1 + 1)
            .await;
    }
    busy.assert_nothing_lost().await;
}
