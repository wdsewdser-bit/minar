mod support;

use harness_runtime::{
    actor::{BoxFuture, ModelStream, RuntimeBackend, ToolExecResult},
    FakeBackend, FakeStepScript, FakeToolRunner, SessionActorConfig, SessionActorHandle, TierRouterConfig,
};
use harness_types::*;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

use support::stored_config;
struct Backend {
    fake: FakeBackend,
    results: Mutex<Vec<(CallId, String, ToolExecResult)>>,
}
impl RuntimeBackend for Backend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }
    fn take_completed_tools(&self, _: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        std::mem::take(&mut *self.results.lock().unwrap())
    }
    fn run_step(&self, r: PreparedRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
}
fn cfg() -> SessionActorConfig {
    let mut f = HarnessFeatures::ultra_saver();
    f.anti_slump_mode = features::AntiSlumpMode::Borrow;
    stored_config(
        SessionId::new("r3"),
        f,
        TierRouterConfig {
            session_id: SessionId::new("r3"),
            baseline_tier: Tier::Low,
            tier_bindings: [(Tier::Low, "low"), (Tier::Med, "med")]
                .into_iter()
                .map(|(tier, model)| TierBindingInfo {
                    tier,
                    primary: TierBindingTarget {
                        provider_id: ProviderId::new("test"),
                        model_id: model.into(),
                        default_thinking: ThinkingLevel::Off,
                    },
                    fallback: None,
                })
                .collect(),
            enabled_pool: vec![],
        },
    )
}
#[tokio::test]
async fn native_escalation_waits_for_next_turn_and_failed_borrow_falls_back_once() {
    let b = Arc::new(Backend { fake: FakeBackend::default(), results: Mutex::new(vec![]) });
    for n in 0..2 {
        b.results.lock().unwrap().push((
            CallId::new(n.to_string()),
            "bash".into(),
            ToolExecResult {
                images: Vec::new(),
                is_error: true,
                slump_signal: Some(harness_runtime::SlumpSignal::BashNonZeroExit { exit_code: 3 }),
                ..ToolExecResult::ok_readonly("exit 3")
            },
        ));
    }
    b.fake.push_scripts([
        FakeStepScript::text("two failures"),
        FakeStepScript::error(ProviderError::Protocol { message: "simulated med failure reasoning_extraction".into() }),
        FakeStepScript::text("low fallback succeeded"),
        FakeStepScript::text("normal low"),
    ]);
    let actor = SessionActorHandle::spawn(cfg(), b.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let first = actor.submit_turn(harness_runtime::TurnRequest::new("fail twice")).await.unwrap();
    assert_eq!(first.effective_target.tier, Tier::Low);
    assert_eq!(b.fake.recorded_requests().len(), 1);
    let second = actor.submit_turn(harness_runtime::TurnRequest::new("next complete turn")).await.unwrap();
    assert_eq!(second.status, events::RunStatus::Succeeded);
    assert!(second
        .events
        .iter()
        .any(|e| matches!(e,PersistentEvent::ProviderWarning{code,..} if code=="SLUMP_GUARD_FALLBACK")));
    let third = actor.submit_turn(harness_runtime::TurnRequest::new("third")).await.unwrap();
    assert_eq!(third.effective_target.tier, Tier::Low);
    assert_eq!(
        b.fake.recorded_requests().iter().map(|r| r.tier).collect::<Vec<_>>(),
        vec![Tier::Low, Tier::Med, Tier::Low, Tier::Low]
    );
    actor.shutdown().await.unwrap();
}
