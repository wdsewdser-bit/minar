//! A hot switch while two Claude children run one command after the other, so that one always runs.
//!
//! Bridge, park gate, MCP adapter and commands are the real ones. Only the model is a script, see the fixture
//! `hot-busy-bridge.mjs`, and the module `keeper` plays the keeper.

use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};
use harness_providers::ClaudeBridgeConfig;
use keeper::Keeper;
use std::sync::atomic::AtomicU64;

pub(in crate::runtime_bridge) mod keeper;

fn fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hot-busy-bridge.mjs")
}

/// What the parent says to a child while it runs.
const MESSAGE: &str = "Look at b.rs too";

/// Each of these tests keeps a dozen processes busy. All at the same time they would starve one another.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

struct Busy {
    f: Fixture,
    keeper: Keeper,
    parent: String,
    workspace: PathBuf,
    deploy: AtomicU64,
    /// Tools of the children in a brain that has handed them over.
    left: Mutex<Vec<Arc<SessionToolRunner>>>,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for Busy {
    /// The old process would be gone, but here its threads still wait at the shells they gave away.
    fn drop(&mut self) {
        for runner in self.left.lock().unwrap().iter() {
            runner.jobs.resume_keeper_bash();
        }
        // A test that fails during the switch leaves its commands frozen, and the runtime would wait for them for ever.
        if std::thread::panicking() {
            let _ = std::fs::write(self.workspace.join("stop"), "");
            for child in ["A", "B"] {
                self.let_command_end(child);
            }
            for (_, _, runner) in self.f.service.hot_sessions() {
                runner.jobs.resume_keeper_bash();
                runner.release_keeper_programs(false);
            }
        }
    }
}

impl Busy {
    async fn start() -> Self {
        let slot = SLOTS.acquire().await.unwrap();
        let f = Fixture::new();
        let workspace = f._dir.path().join("data/workspaces/isolated");
        std::fs::create_dir_all(&workspace).unwrap();
        let keeper = Keeper::start(f._dir.path());
        Self::configure(&f, &f.service.registry, &keeper);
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
        let busy = Self { f, keeper, parent, workspace, deploy: 80.into(), left: Default::default(), _slot: slot };
        busy.f.until("both children run commands", || busy.finished("A") >= 2 && busy.finished("B") >= 2).await;
        busy
    }

    fn configure(f: &Fixture, registry: &ProviderRegistry, keeper: &Keeper) {
        registry.set_keeper_processes(keeper.commands.clone()).unwrap();
        let config = ClaudeBridgeConfig {
            bridge_script: Some(fixture_script()),
            claude_config_dir: Some(f._dir.path().join("claude-home")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        };
        registry.set_claude_bridge(Arc::new(ClaudeBridge::with_runner(config, keeper.bridges.clone())));
        registry.bridge_mcp().set_hot_keeper_endpoint(keeper.pipe.clone());
        registry.register(ProviderEntry {
            id: "busy".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://fixture".into(),
            models: vec!["claude-low".into()],
            has_key: true,
            provider: None,
        });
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
        self.keeper.commands.started().iter().filter(|line| line.contains(&format!("relay {child} "))).count()
    }

    /// Wait until each child runs a command that does not end: A a shell, B a script with a shell.
    async fn hold_commands(&self) {
        for child in ["A", "B"] {
            let _ = std::fs::remove_file(self.workspace.join(format!("holding-{child}")));
            std::fs::write(self.workspace.join(format!("hold-{child}")), "").unwrap();
        }
        let held = |child: &str| self.workspace.join(format!("holding-{child}")).exists();
        self.f.until("a long command of each child runs", || held("A") && held("B")).await;
    }
    fn let_command_end(&self, child: &str) {
        let _ = std::fs::remove_file(self.workspace.join(format!("hold-{child}")));
    }

    /// The script of B asks the keeper something and gets no answer, so it cannot be handed over. It sleeps between two
    /// questions: a switch that begins and ends in that time would find it ready.
    async fn silence_script(&self) {
        let commands = &self.keeper.commands;
        commands.scripts_are_silent.store(true, Ordering::Release);
        self.f.until("the script of B waits for the keeper", || commands.script_waits.load(Ordering::Acquire)).await;
    }

    /// Each child gets the result of its command, and runs another one.
    async fn go_on(&self) {
        let before = (self.finished("A"), self.finished("B"));
        self.let_command_end("A");
        self.let_command_end("B");
        self.f
            .until("both children go on", || self.finished("A") > before.0 + 1 && self.finished("B") > before.1 + 1)
            .await;
    }

    /// Let the child ask for a new window. Returns the first message that it gets there.
    async fn next_window(&self, child: &str) -> String {
        let children = self.f.events(&self.parent, "subagent.started");
        let id = &children.iter().find(|started| started["subagent_name"] == child).unwrap()["child_id"];
        let switches = || self.f.events(id.as_str().unwrap(), "context.bridge_handoff").len();
        let before = switches();
        std::fs::write(self.workspace.join(format!("window-{child}")), "").unwrap();
        self.f.until("the next window of the child", || switches() > before).await;
        let unanswered = self.workspace.join(format!("unanswered-{child}")).exists();
        assert!(!unanswered, "the window of {child} changes at the end of the batch that asked for it");
        std::fs::read_to_string(self.workspace.join(format!("prompt-{child}.txt"))).unwrap()
    }

    /// Drain the old brain, and run `during` at the same time.
    async fn fence(&self, during: impl std::future::Future<Output = ()>) -> Vec<u8> {
        self.keeper.verdict.set("queued");
        let ingress = crate::HotWriteGate::default();
        let deploy = self.deploy.fetch_add(1, Ordering::AcqRel) + 1;
        let fence = self.f.service.hot_fence_manifest(deploy, &ingress);
        let (manifest, ()) = tokio::join!(tokio::time::timeout(Duration::from_secs(60), fence), during);
        let blockers = || self.f.service.hot_deploy_health().hot_deploy_blockers;
        let manifest = manifest.unwrap_or_else(|_| panic!("the drain finds no moment to switch: {:?}", blockers()));
        let manifest = manifest.unwrap();
        let packed: Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(packed["turns"].as_array().unwrap().len(), 2, "both children are handed over");
        manifest
    }

    async fn give_up(&self) {
        self.f.service.hot_abort(self.deploy.load(Ordering::Acquire), None, "").await.unwrap();
        self.keeper.verdict.set("not_switched");
    }

    /// Let a new brain take the children over.
    async fn take_over(&self, manifest: &[u8]) -> Arc<RuntimeService> {
        let (old, deploy) = (&self.f.service, self.deploy.load(Ordering::Acquire));
        let children = old.registry.hot_child_actors().into_iter().map(|(_, _, runner)| runner);
        self.left.lock().unwrap().extend(children);
        old.hot_commit_detach(deploy, manifest).await.unwrap();
        // The old process would be gone by now. Here it still shuts down, and must not wait for these children.
        old.registry.subagent_runs.lock().unwrap().values().for_each(|run| run.done.cancel());
        let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
        Self::configure(&self.f, &registry, &self.keeper);
        let bindings = old.default_bindings.lock().unwrap().clone();
        let new = Arc::new(RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings));
        self.f.restarts.lock().unwrap().push(new.clone());
        new.hot_bind_manifest(manifest).await.unwrap();
        new.hot_attach_after_go(manifest).await.unwrap();
        self.keeper.verdict.set("switched");
        self.keeper.bridges.release_all(deploy);
        new.hot_resume_native(deploy, None, Some("[Deployment 81] Switched to next.")).await.unwrap();
        new
    }

    /// Let the children end. Every command ran once, and its child has read the result.
    async fn assert_nothing_lost(&self, children: &[&str]) {
        std::fs::write(self.workspace.join("stop"), "").unwrap();
        let output = |child: &str| {
            let mark = format!("RESULTS_{child}:");
            let cards = self.f.events(&self.parent, "input.enqueued").into_iter().map(|card| card.to_string());
            let text = cards.into_iter().find(|text| text.contains(&mark))?;
            let from = text.find(&mark)? + mark.len();
            Some(text[from..].split(';').next()?.to_owned())
        };
        self.f.until("the results reach the parent", || children.iter().all(|child| output(child).is_some())).await;
        // Without its conversation the parent would read its first message again, and start two more children.
        let warnings = self.f.events(&self.parent, "provider.warning");
        assert_eq!(self.f.events(&self.parent, "subagent.started").len(), 2, "the parent was told {warnings:?}");
        for child in children {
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
    busy.go_on().await;
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// The model of A was still thinking when the drain began. The first command of its next batch is held, and
/// the SDK does not even send the second one, so both are open tools that no brain has started.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_goes_through_when_a_held_child_sends_its_next_batch() {
    let busy = Busy::start().await;
    let think = busy.workspace.join("think-A");
    std::fs::write(&think, "").unwrap();
    busy.f.until("A thinks", || busy.workspace.join("thinking-A").exists()).await;
    let started = busy.started("A");
    let mcp = busy.f.service.registry.bridge_mcp();
    let manifest = busy
        .fence(async {
            busy.f.until("both children are held", || mcp.hot_blocked_sessions() == 2).await;
            std::fs::remove_file(&think).unwrap();
        })
        .await;
    assert_eq!(busy.started("A"), started, "the old brain does not start the batch");
    busy.take_over(&manifest).await;
    busy.go_on().await;
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// Neither command ends before the new brain runs. It takes both over, and their calls get the results there.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shell_and_a_script_run_on_during_the_switch() {
    let busy = Busy::start().await;
    busy.hold_commands().await;
    let manifest = busy.fence(async {}).await;
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(packed["version"], WITH_HELD_CALLS, "an older release must not take these commands over");
    busy.take_over(&manifest).await;
    busy.go_on().await;
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// The commands were frozen already when the switch was given up. The next attempt freezes them again.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn frozen_commands_return_to_the_old_brain_when_the_switch_is_given_up() {
    let busy = Busy::start().await;
    let mcp = busy.f.service.registry.bridge_mcp();
    for tries_again in [false, true] {
        busy.hold_commands().await;
        busy.fence(async {}).await;
        busy.give_up().await;
        if tries_again {
            busy.f.until("both calls are back", || mcp.hot_requests_pending() == 2).await;
            let manifest = busy.fence(async {}).await;
            busy.take_over(&manifest).await;
        }
        busy.go_on().await;
    }
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// The call of A is frozen when its command ends, and the switch still waits for the script of B.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_that_comes_after_the_freeze_is_handed_over() {
    let busy = Busy::start().await;
    busy.hold_commands().await;
    let mcp = busy.f.service.registry.bridge_mcp();
    busy.silence_script().await;
    let manifest = busy
        .fence(async {
            busy.f.until("both calls are frozen", || mcp.hot_requests_pending() == 0).await;
            busy.let_command_end("A");
            // Without this wait the old brain may not have read that end yet. Then it hands the shell itself over.
            let kept = |runner: &SessionToolRunner| !runner.kept_calls.finished().is_empty();
            let sessions = || busy.f.service.hot_sessions();
            busy.f
                .until("the old brain keeps the result of A", || sessions().iter().any(|(_, _, tools)| kept(tools)))
                .await;
            busy.keeper.commands.scripts_are_silent.store(false, Ordering::Release);
        })
        .await;
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    let finished = packed["keeper_tools"]["finished_calls"].as_array().map_or(0, Vec::len);
    assert_eq!(finished, 1, "the result of A is in the manifest");
    busy.take_over(&manifest).await;
    busy.go_on().await;
    busy.assert_nothing_lost(&["A", "B"]).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_is_stopped_after_the_switch_stops_its_command() {
    let busy = Busy::start().await;
    busy.hold_commands().await;
    let manifest = busy.fence(async {}).await;
    let new = busy.take_over(&manifest).await;
    let runs_shell = |runner: &SessionToolRunner| runner.jobs.list().iter().any(|job| job.command.contains("relay A"));
    let children = new.registry.hot_child_actors();
    let a =
        children.into_iter().find(|(_, _, runner)| runs_shell(runner)).expect("the new brain runs the shell of A").0;
    let finished = busy.finished("A");
    new.session_stop_subagent(json!({"session_id":busy.parent, "subagent_id":a})).unwrap();
    let running = || busy.keeper.commands.running();
    busy.f.until("the shell of A is stopped", || !running().iter().any(|id| id.starts_with("job-exec"))).await;
    busy.let_command_end("B");
    busy.f.until("B goes on", || busy.finished("B") > finished + 1).await;
    assert_eq!(busy.finished("A"), finished);
    busy.assert_nothing_lost(&["B"]).await;
}

/// The new process has never sent a request of these children, and still has to know whose quota they spend.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn children_that_were_handed_over_hear_that_the_quota_is_nearly_used_up() {
    let busy = Busy::start().await;
    let manifest = busy.fence(async {}).await;
    let new = busy.take_over(&manifest).await;
    std::fs::write(busy.workspace.join("quota-high"), "").unwrap();
    let bridge = new.registry.claude_bridge().unwrap();
    busy.f.until("the account reports its quota", || bridge.cached_usage()["stale"] == false).await;
    new.quota_tick(auth::now_ms()).unwrap();
    let told = |child: &str| {
        let warnings = busy.f.events(child, "provider.warning");
        warnings.iter().any(|event| event["code"] == "QUOTA_CHILD_NOTICE" && event["state"] == "told")
    };
    let children: Vec<_> = new.registry.hot_child_actors().into_iter().map(|(child, ..)| child).collect();
    assert_eq!(children.len(), 2);
    busy.f.until("both children are told", || children.iter().all(|child| told(child))).await;
    let prompt = busy.next_window("A").await;
    assert!(prompt.contains("Wrap up now."), "the next window knows the notice too: {prompt}");
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// The old process gave each child a message, B the answer to its question. In the new one both still get the window
/// that they ask for, and it knows the message.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_before_the_switch_does_not_cost_a_child_its_next_window() {
    let busy = Busy::start().await;
    std::fs::write(busy.workspace.join("question-B"), "").unwrap();
    busy.f.runs_finish(&busy.parent, 2).await; // The parent has read the question.
    for child in ["A", "B"] {
        let tell = json!({"action":"send", "names":[child], "task":MESSAGE});
        let told = busy.f.subagent(&busy.parent, tell).await;
        assert!(told.output.contains("\"delivered\""), "{}", told.output);
    }
    let manifest = busy.fence(async {}).await;
    busy.take_over(&manifest).await;
    for child in ["A", "B"] {
        let prompt = busy.next_window(child).await;
        assert!(prompt.contains(MESSAGE), "the next window of {child} knows the message: {prompt}");
    }
    busy.go_on().await;
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// A model reads a message together with the results of its tools. After the last one it is too late for that, and the
/// session that sent the message has to know.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_during_the_last_answer_comes_back_with_the_report() {
    let busy = Busy::start().await;
    let [hold, held] = ["think-A-last", "thinking-A-last"].map(|name| busy.workspace.join(name));
    std::fs::write(&hold, "").unwrap();
    std::fs::write(busy.workspace.join("stop"), "").unwrap();
    busy.f.until("A begins its last answer", || held.exists()).await;
    let told = busy.f.subagent(&busy.parent, json!({"action":"send", "names":["A"], "task":MESSAGE})).await;
    assert!(told.output.contains("\"delivered\""), "{}", told.output);
    std::fs::remove_file(hold).unwrap();
    busy.assert_nothing_lost(&["A", "B"]).await;
    let cards = busy.f.events(&busy.parent, "input.enqueued").into_iter().map(|card| card.to_string());
    let about: Vec<_> = cards.filter(|card| card.contains(MESSAGE)).collect();
    assert_eq!(about.len(), 1, "{about:?}");
    assert!(about[0].contains("RESULTS_A:") && about[0].contains("it ended before it read"), "{about:?}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_holds_the_next_commands_and_lets_them_run_when_it_is_given_up() {
    let busy = Busy::start().await;
    let mcp = busy.f.service.registry.bridge_mcp();
    for round in 0..2 {
        if round == 0 {
            // The keeper gives up while the brain still waits for the script of B.
            busy.hold_commands().await;
            busy.silence_script().await;
            tokio::select! {
                _ = busy.fence(async {}) => panic!("the script of B cannot be handed over"),
                () = busy.f.until("both children are held", || mcp.hot_blocked_sessions() == 2) => {}
            }
            busy.keeper.commands.scripts_are_silent.store(false, Ordering::Release);
        } else {
            busy.fence(async {}).await;
        }
        let started = busy.keeper.commands.started();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(busy.keeper.commands.started(), started, "no command starts during the drain");
        busy.give_up().await;
        busy.go_on().await;
    }
    busy.assert_nothing_lost(&["A", "B"]).await;
}

/// The brain ends because its keeper is gone, before there was a verdict. A thread that waited for one would
/// keep the process alive for ever.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn frozen_commands_let_a_brain_end_whose_keeper_is_gone() {
    let busy = Busy::start().await;
    busy.hold_commands().await;
    busy.fence(async {}).await;
    let service = &busy.f.service;
    let runners: Vec<_> = service.registry.hot_child_actors().into_iter().map(|(_, _, runner)| runner).collect();
    busy.keeper.commands.gone.store(true, Ordering::Release);
    service.shutdown_backends(Duration::from_secs(5)).await;
    let waits = |runner: &Arc<SessionToolRunner>| runner.jobs.list().iter().any(|job| !job.state.is_terminal());
    busy.f.until("both commands are given up", || !runners.iter().any(waits)).await;
    // The process would be gone now. Here the parked turns still have to end.
    let _ = service.hot_abort(busy.deploy.load(Ordering::Acquire), None, "").await;
}
