//! One batch of tool calls: order, parallel calls, panics.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_runtime::actor::BoxFuture;
use harness_runtime::{SessionActorHandle, SessionActorState, ToolExecResult, ToolRunner, TurnRequest};
use harness_types::events::RunStatus;
use harness_types::{CallId, HarnessFeatures, ModelSelector, OverrideDuration, RequestCapabilities, SessionId, Tier};
use serde_json::{json, Value};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, shared_opus_router};
use crate::support::scripted::spawn_actor;
use crate::support::stored_config;

#[tokio::test]
async fn a_stopped_tool_batch_still_reports_what_its_finished_calls_did() {
    struct WriteThenHang {
        hanging: Arc<Notify>,
    }
    impl ToolRunner for WriteThenHang {
        fn execute(
            &self,
            call_id: CallId,
            _name: String,
            _input: Value,
            cancel: CancellationToken,
        ) -> BoxFuture<ToolExecResult> {
            let hanging = Arc::clone(&self.hanging);
            Box::pin(async move {
                if call_id.as_str() == "writes" {
                    return ToolExecResult { applied_file_changes: 2, ..ToolExecResult::ok_readonly("written") };
                }
                hanging.notify_one();
                cancel.cancelled().await;
                ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("stopped") }
            })
        }
    }

    let backend = Arc::new(FakeBackend::default());
    let call = |id: &str| (CallId::new(id), "h.write".to_string(), json!({"path": id}));
    backend.push_scripts([FakeStepScript::tool_calls(vec![call("writes"), call("hangs")])]);
    let hanging = Arc::new(Notify::new());
    let actor = SessionActorHandle::spawn(
        stored_config(SessionId::new("sess-test"), HarnessFeatures::ultra_saver(), agy_claude_router(Tier::Med)),
        backend,
        Arc::new(WriteThenHang { hanging: Arc::clone(&hanging) }),
    )
    .unwrap();
    let turn = actor.submit_turn_channel(TurnRequest::new("edit two files")).await.unwrap();
    hanging.notified().await;
    assert!(actor.cancel_active_turn().await.unwrap());

    let outcome = turn.await.unwrap().unwrap();
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(outcome.applied_file_changes, 2);
    assert_eq!(outcome.tool_outputs[0].call_id, CallId::new("writes"));
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_panic_fails_turn_reverts_tier_and_returns_actor_to_idle() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("c1".into()), "h.bash".into(), json!({"cmd": "panic"}))]),
        FakeStepScript::text("recovered next turn"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_panic("simulated host tool panic");

    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), tools);

    let panicked = handle
        .submit_turn(TurnRequest::new("panic turn").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("actor stays alive after tool panic");

    assert_eq!(panicked.status, RunStatus::Failed);
    assert!(panicked.error.as_deref().unwrap_or("").contains("panicked"));
    assert!(panicked.reverted_to_baseline);
    assert_eq!(panicked.post_turn_target.tier, Tier::Low);

    let snap = handle.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Idle);
    assert_eq!(snap.active.tier, Tier::Low);

    let next = handle.submit_turn(TurnRequest::new("after panic")).await.expect("subsequent turn ok");
    assert_eq!(next.status, RunStatus::Succeeded);
    assert_eq!(next.assistant_text, "recovered next turn");
}

#[tokio::test]
async fn tool_panic_is_attributed_to_the_panicking_call_only() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_script(FakeStepScript::tool_calls(vec![
        (CallId("c1".into()), "h.read".into(), json!({"path": "a.rs"})),
        (CallId("c2".into()), "h.bash".into(), json!({"cmd": "boom"})),
        (CallId("c3".into()), "h.read".into(), json!({"path": "b.rs"})),
    ]));
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_result(ToolExecResult::ok_readonly("first call really finished"));
    tools.push_panic("disk exploded");
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), backend, tools);
    let outcome = handle.submit_turn(TurnRequest::new("panic one of three")).await.expect("actor survives");

    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.error.as_deref().unwrap_or("").contains("disk exploded"), "{:?}", outcome.error);
    let by_id = |id: &str| outcome.tool_outputs.iter().find(|o| o.call_id.0 == id);
    let first = by_id("c1").expect("c1 keeps its real result");
    assert!(!first.is_error && first.output == "first call really finished");
    let second = by_id("c2").expect("c2 records the panic");
    assert!(
        second.is_error && second.output.contains("panicked") && second.output.contains("disk exploded"),
        "{}",
        second.output
    );
    assert!(by_id("c3").is_none(), "c3 never ran and must not be reported as panicked or executed");
    assert!(!outcome.tool_outputs.iter().any(|o| o.output.contains("cancel")));
}

struct ParallelBatchProbeTools {
    first_barrier: Arc<Barrier>,
    second_barrier: Arc<Barrier>,
    write_started: Arc<AtomicBool>,
    reads_finished_before_write: Arc<AtomicUsize>,
    write_finished: Arc<AtomicBool>,
    post_write_saw_write_done: Arc<AtomicBool>,
}

impl ToolRunner for ParallelBatchProbeTools {
    fn execute(&self, call_id: CallId, name: String, _: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
        let first_barrier = self.first_barrier.clone();
        let second_barrier = self.second_barrier.clone();
        let write_started = self.write_started.clone();
        let reads_finished_before_write = self.reads_finished_before_write.clone();
        let write_finished = self.write_finished.clone();
        let post_write_saw_write_done = self.post_write_saw_write_done.clone();
        Box::pin(async move {
            match call_id.as_str() {
                "r1" | "r2" | "r3" => {
                    // Barrier::new(3) ONLY passes if all 3 read calls are executing concurrently!
                    first_barrier.wait().await;
                    // Deliberately finish r1 slower than r3 to prove deterministic result ordering.
                    if call_id.as_str() == "r1" {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    assert!(
                        !write_started.load(Ordering::SeqCst),
                        "mutating write must not start before prior read batch completes"
                    );
                    reads_finished_before_write.fetch_add(1, Ordering::SeqCst);
                    ToolExecResult::ok_readonly(format!("out-{name}-{}", call_id.as_str()))
                }
                "w1" => {
                    write_started.store(true, Ordering::SeqCst);
                    assert_eq!(
                        reads_finished_before_write.load(Ordering::SeqCst),
                        3,
                        "all 3 prior read calls must finish before mutating write starts"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    write_finished.store(true, Ordering::SeqCst);
                    ToolExecResult::ok_readonly("out-write-w1")
                }
                "r4" | "r5" => {
                    if write_finished.load(Ordering::SeqCst) {
                        post_write_saw_write_done.store(true, Ordering::SeqCst);
                    }
                    assert!(
                        write_finished.load(Ordering::SeqCst),
                        "post-write reads must not start before mutating write finishes"
                    );
                    // Barrier::new(2) proves the trailing 2 reads ALSO run concurrently!
                    second_barrier.wait().await;
                    ToolExecResult::ok_readonly(format!("out-{name}-{}", call_id.as_str()))
                }
                other => panic!("unexpected call {other}"),
            }
        })
    }
}

#[tokio::test]
async fn parallel_readonly_tool_batch_runs_concurrently_preserves_order_and_respects_mutating_barrier() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (CallId::new("r1"), "read".into(), json!({"path": "1.rs"})),
            (CallId::new("r2"), "grep".into(), json!({"pattern": "foo"})),
            (CallId::new("r3"), "glob".into(), json!({"pattern": "*.rs"})),
            (CallId::new("w1"), "write".into(), json!({"path": "out.rs"})),
            (CallId::new("r4"), "read".into(), json!({"path": "2.rs"})),
            (CallId::new("r5"), "read".into(), json!({"path": "3.rs"})),
        ]),
        FakeStepScript::text("batch done"),
    ]);

    let probe = Arc::new(ParallelBatchProbeTools {
        first_barrier: Arc::new(Barrier::new(3)),
        second_barrier: Arc::new(Barrier::new(2)),
        write_started: Arc::new(AtomicBool::new(false)),
        reads_finished_before_write: Arc::new(AtomicUsize::new(0)),
        write_finished: Arc::new(AtomicBool::new(false)),
        post_write_saw_write_done: Arc::new(AtomicBool::new(false)),
    });
    let cfg = stored_config(
        SessionId::new("parallel-ro"),
        HarnessFeatures::default(),
        shared_opus_router("parallel-ro", Tier::Low),
    );
    let actor = SessionActorHandle::spawn(cfg, backend, probe.clone()).unwrap();

    let outcome =
        tokio::time::timeout(Duration::from_secs(5), actor.submit_turn(TurnRequest::new("run parallel reads")))
            .await
            .expect("parallel read barriers must NOT deadlock")
            .unwrap();

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(probe.post_write_saw_write_done.load(Ordering::SeqCst));
    let ordered_ids: Vec<&str> = outcome.tool_outputs.iter().map(|o| o.call_id.as_str()).collect();
    assert_eq!(
        ordered_ids,
        vec!["r1", "r2", "r3", "w1", "r4", "r5"],
        "tool output ordering must stay 100% deterministic"
    );
    assert_eq!(outcome.tool_outputs[0].output, "out-read-r1");
    assert_eq!(outcome.tool_outputs[2].output, "out-glob-r3");
    actor.shutdown().await.unwrap();
}
