//! 模型自己管理窗口时仅超限强制 / Model-managed windows force only past the limit.
use harness_context::HandoffAction;
use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_types::{HarnessFeatures, RequestCapabilities};

#[test]
fn model_managed_window_forces_only_at_the_limit() {
    let engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::claude_subscription();
    let features = HarnessFeatures::default();
    let decide = |tokens| engine.evaluate_handoff(tokens, &features, &caps, None);
    let limit = decide(1).effective_limit;
    let near = decide(limit * 95 / 100);
    assert!(matches!(near.action, HandoffAction::ForceHandoff { .. }));
    assert_eq!(engine.soften_for_model_managed(near).action, HandoffAction::Urge);
    assert!(matches!(engine.soften_for_model_managed(decide(limit)).action, HandoffAction::ForceHandoff { .. }));
}
