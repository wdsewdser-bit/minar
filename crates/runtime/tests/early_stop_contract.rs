use harness_runtime::{
    actor::{BoxFuture, ModelStream},
    early_stop::*,
    *,
};
use harness_types::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn test_router_config(baseline_tier: Tier) -> TierRouterConfig {
    let agy = ProviderId("agy".to_string());
    let claude = ProviderId("claude".to_string());
    TierRouterConfig {
        session_id: SessionId("sess-test".to_string()),
        baseline_tier,
        tier_bindings: vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "gemini-flash".to_string(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "4h".to_string(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "opus".to_string(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "fable".to_string(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ],
        enabled_pool: vec![
            ModelPoolItem {
                provider_id: agy.clone(),
                model_id: "gemini-flash".to_string(),
                alias: "agy/flash".to_string(),
                default_thinking: ThinkingLevel::Off,
                supports_vision: false,
                context_window: 128_000,
                max_output_tokens: 8_192,
            },
            ModelPoolItem {
                provider_id: agy,
                model_id: "4h".to_string(),
                alias: "agy/4h".to_string(),
                default_thinking: ThinkingLevel::Medium,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude.clone(),
                model_id: "opus".to_string(),
                alias: "claude/opus".to_string(),
                default_thinking: ThinkingLevel::High,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude,
                model_id: "fable".to_string(),
                alias: "claude/fable".to_string(),
                default_thinking: ThinkingLevel::XHigh,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 32_768,
            },
        ],
    }
}

struct Backend {
    fake: FakeBackend,
    enabled: bool,
    probability: Option<f64>,
    calls: AtomicUsize,
    records: Mutex<Vec<(EarlyStopContext, EarlyStopDecision, bool, String)>>,
    started: Option<Arc<Notify>>,
    release: Option<Arc<Notify>>,
}
impl Backend {
    fn new(probability: Option<f64>) -> Self {
        Self {
            fake: FakeBackend::default(),
            enabled: true,
            probability,
            calls: AtomicUsize::new(0),
            records: Mutex::new(vec![]),
            started: None,
            release: None,
        }
    }
}
impl RuntimeBackend for Backend {
    fn capabilities(&self) -> RequestCapabilities {
        self.fake.capabilities()
    }
    fn run_step(
        &self,
        req: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(req, cancel)
    }
    fn early_stop_enabled(&self) -> bool {
        self.enabled
    }
    fn decide_early_stop(&self, _context: EarlyStopContext) -> BoxFuture<EarlyStopDecision> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (p, started, release) = (self.probability, self.started.clone(), self.release.clone());
        Box::pin(async move {
            if let Some(n) = started {
                n.notify_one();
            }
            if let Some(n) = release {
                n.notified().await;
            }
            EarlyStopDecision {
                probability: p,
                reason: if p.is_none() { "unavailable" } else { "semantic_decision" }.into(),
                duration_ms: 0,
            }
        })
    }
    fn record_early_stop(&self, c: &EarlyStopContext, d: &EarlyStopDecision, r: bool, reason: &str) {
        self.records.lock().unwrap().push((c.clone(), d.clone(), r, reason.into()));
    }
}
fn spawn(backend: Arc<Backend>) -> SessionActorHandle {
    SessionActorHandle::spawn(
        SessionActorConfig::new(
            SessionId("sess-test".into()),
            HarnessFeatures::ultra_saver(),
            test_router_config(Tier::Low),
        ),
        backend,
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap()
}
#[tokio::test]
async fn resumes_once_per_user_turn_preserves_prefix_target_and_tools() {
    let b = Arc::new(Backend::new(Some(0.99)));
    b.fake.push_scripts([
        FakeStepScript::text("接下来还要修复并运行测试。要继续吗？"),
        FakeStepScript::text("还有剩余步骤。"),
        FakeStepScript::text("接下来验证。"),
        FakeStepScript::text("完成"),
    ]);
    let actor = spawn(b.clone());
    for _ in 0..2 {
        let out = actor.submit_turn(TurnRequest::new("修复并验证")).await.unwrap();
        assert_eq!(out.steps_executed, 2);
    }
    assert_eq!(b.calls.load(Ordering::SeqCst), 2);
    let req = b.fake.recorded_requests();
    assert_eq!(req.len(), 4);
    assert_eq!(req[0].model_id, req[1].model_id);
    assert_eq!(req[0].tier, req[1].tier);
    assert_eq!(req[0].tools_schema, req[1].tools_schema);
    assert_eq!(req[0].system_layers, req[1].system_layers);
    assert_eq!(req[0].messages, req[1].messages[..req[0].messages.len()]);
    assert!(req[1]
        .messages
        .last()
        .unwrap()
        .blocks
        .iter()
        .any(|b| matches!(b,Block::HarnessNote{source,text} if source=="early_stop"&&text==CONTINUE_NOTE)));
    let records = b.records.lock().unwrap();
    assert_eq!(records.iter().filter(|r| r.2).count(), 2);
    assert_eq!(records.iter().filter(|r| r.3 == "resume_limit").count(), 2);
    assert_eq!(records[0].0.step_id.as_str(), format!("{}-step-1", records[0].0.run_id));
    drop(records);
    actor.shutdown().await.unwrap();
}
#[tokio::test]
async fn semantic_no_including_password_product_choice_completed_plan_and_optional_suggestions() {
    for text in [
        "还需要你提供密码后才能继续",
        "下一步需要你决定产品采用 A 还是 B",
        "已经完成",
        "以下是你要的计划",
        "已修复；可选的下一步是优化",
    ] {
        let b = Arc::new(Backend::new(Some(0.01)));
        b.fake.push_scripts([FakeStepScript::text(text)]);
        let actor = spawn(b.clone());
        let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
        assert_eq!(out.steps_executed, 1);
        assert_eq!(
            b.calls.load(Ordering::SeqCst),
            usize::from(harness_types::early_stop::has_continuation_signal(text))
        );
        assert!(!b.records.lock().unwrap()[0].2);
        actor.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn structure_is_mandatory_even_for_probability_one_and_moderate_scores_never_resume() {
    for (text, p) in [
        ("Actor 文件作用已概括；工具输出被压缩，后面的实现没有读到。", 1.0),
        ("接下来运行测试", 0.84),
        ("下一步验证", 0.89),
    ] {
        let b = Arc::new(Backend::new(Some(p)));
        b.fake.push_scripts([FakeStepScript::text(text)]);
        let actor = spawn(b.clone());
        let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
        assert_eq!(out.steps_executed, 1);
        assert!(!b.records.lock().unwrap()[0].2);
        actor.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn unavailable_or_disabled_never_resumes() {
    for enabled in [true, false] {
        let mut b = Backend::new(None);
        b.enabled = enabled;
        b.fake.push_scripts([FakeStepScript::text("接下来还需要测试")]);
        let b = Arc::new(b);
        let actor = spawn(b.clone());
        let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
        assert_eq!(out.steps_executed, 1);
        assert_eq!(b.calls.load(Ordering::SeqCst), usize::from(enabled));
        actor.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn abnormal_finish_and_provider_errors_do_not_call_decider() {
    for kind in ["error", "cancelled", "length", "denied", "eof"] {
        let b = Arc::new(Backend::new(Some(1.0)));
        let mut script = FakeStepScript::text("下一步继续做");
        if kind == "eof" {
            script.events.pop();
        } else {
            script.events[1] = Ok(ModelEvent::Finished { finish_reason: kind.into(), native_finish_reason: None });
        }
        b.fake.push_scripts([script]);
        let actor = spawn(b.clone());
        actor.submit_turn(TurnRequest::new("work")).await.unwrap();
        assert_eq!(b.calls.load(Ordering::SeqCst), 0);
        actor.shutdown().await.unwrap();
    }
    for err in [ProviderError::Cancelled, ProviderError::Protocol { message: "broken".into() }] {
        let b = Arc::new(Backend::new(Some(1.0)));
        let mut s = FakeStepScript::text("unfinished");
        s.events = vec![Err(err)];
        b.fake.push_scripts([s]);
        let actor = spawn(b.clone());
        let _ = actor.submit_turn(TurnRequest::new("work")).await;
        assert_eq!(b.calls.load(Ordering::SeqCst), 0);
        actor.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn new_user_turn_during_decision_suppresses_continuation() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut b = Backend::new(Some(1.0));
    b.started = Some(started.clone());
    b.release = Some(release.clone());
    b.fake.push_scripts([FakeStepScript::text("还需要做"), FakeStepScript::text("新的问题")]);
    let b = Arc::new(b);
    let actor = spawn(b.clone());
    let first = actor.submit_turn_channel(TurnRequest::new("work")).await.unwrap();
    started.notified().await;
    let second = actor.submit_turn_channel(TurnRequest::new("new question")).await.unwrap();
    // Snapshot is serialized after SubmitTurn, so the queued user input is visible first.
    actor.snapshot().await.unwrap();
    release.notify_one();
    let out = first.await.unwrap().unwrap();
    assert_eq!(out.steps_executed, 1);
    assert!(b.records.lock().unwrap().iter().any(|r| !r.2 && r.3 == "user_interrupted"));
    actor.shutdown().await.unwrap();
    let _ = second.await;
}
#[tokio::test]
async fn empty_response_and_step_budget_do_not_call_decider() {
    for text in ["", "remaining steps"] {
        let b = Arc::new(Backend::new(Some(1.0)));
        b.fake.push_scripts([FakeStepScript::text(text)]);
        let mut config = SessionActorConfig::new(
            SessionId("sess-test".into()),
            HarnessFeatures::ultra_saver(),
            test_router_config(Tier::Low),
        );
        config.max_steps_per_turn = 1;
        let actor = SessionActorHandle::spawn(config, b.clone(), Arc::new(FakeToolRunner::new())).unwrap();
        let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
        assert_eq!(out.steps_executed, 1);
        assert_eq!(b.calls.load(Ordering::SeqCst), 0);
        actor.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn cancel_during_decision_remains_responsive_and_never_continues() {
    let started = Arc::new(Notify::new());
    let mut b = Backend::new(Some(1.0));
    b.started = Some(started.clone());
    b.release = Some(Arc::new(Notify::new()));
    b.fake.push_scripts([FakeStepScript::text("还需要做")]);
    let b = Arc::new(b);
    let actor = spawn(b.clone());
    let reply = actor.submit_turn_channel(TurnRequest::new("work")).await.unwrap();
    started.notified().await;
    actor.cancel_active_turn().await.unwrap();
    let out = reply.await.unwrap().unwrap();
    assert_eq!(out.status, events::RunStatus::Cancelled);
    assert_eq!(b.fake.recorded_requests().len(), 1);
    assert!(!b.records.lock().unwrap()[0].2);
    actor.shutdown().await.unwrap();
}
