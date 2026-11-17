use harness_runtime::{
    actor::{BoxFuture, ModelStream},
    cache_keepalive::*,
    *,
};
use harness_types::*;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
struct B {
    fake: FakeBackend,
    n: Arc<AtomicUsize>,
}
impl RuntimeBackend for B {
    fn capabilities(&self) -> RequestCapabilities {
        self.fake.capabilities()
    }
    fn run_step(
        &self,
        r: PreparedRequest,
        c: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
    fn cache_keepalive_policy(&self, _: &PreparedRequest) -> Option<Policy> {
        Some(Settings::default().resolve("p", "m", "anthropic", None))
    }
    fn cache_keepalive(
        &self,
        _: PreparedRequest,
        _: CancellationToken,
    ) -> BoxFuture<Result<Probe, ProviderError>> {
        self.n.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Probe {
                hit: Some(true),
                ..Default::default()
            })
        })
    }
}
#[tokio::test(start_paused = true)]
async fn model_change_waits_for_real_cache_hit() {
    let config = TierRouterConfig {
        baseline_tier: Tier::Low,
        tier_bindings: [Tier::Low, Tier::Med, Tier::High, Tier::XHigh]
            .into_iter()
            .map(|tier| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("p"),
                    model_id: if tier == Tier::Low { "one" } else { "two" }.into(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            })
            .collect(),
        session_id: SessionId::new("model-test"),
        enabled_pool: vec![],
    };
    let b = Arc::new(B {
        fake: FakeBackend::default(),
        n: Arc::new(AtomicUsize::new(0)),
    });
    b.fake.push_scripts([
        FakeStepScript::text_with_cache_read("OK", 8000),
        FakeStepScript::text_with_cache_read("miss", 0),
        FakeStepScript::text_with_cache_read("hit", 8000),
    ]);
    let a = SessionActorHandle::spawn(
        SessionActorConfig::new(
            SessionId::new("model-test"),
            HarnessFeatures::ultra_saver(),
            config,
        ),
        b.clone(),
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap();
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    a.set_effort(ModelSelector {
        tier: Some(Tier::Med),
        explicit_model: None,
        thinking: Some(ThinkingLevel::Off),
        duration: OverrideDuration::Pinned,
    })
    .await
    .unwrap();
    tokio::time::advance(Duration::from_secs(245)).await;
    a.snapshot().await.unwrap();
    assert_eq!(b.n.load(Ordering::SeqCst), 0);
    a.submit_turn(TurnRequest::new("miss baseline"))
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(245)).await;
    a.snapshot().await.unwrap();
    assert_eq!(b.n.load(Ordering::SeqCst), 0);
    a.submit_turn(TurnRequest::new("hit baseline"))
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(245)).await;
    tokio::task::yield_now().await;
    a.snapshot().await.unwrap();
    assert_eq!(b.n.load(Ordering::SeqCst), 1);
    a.shutdown().await.unwrap();
}
