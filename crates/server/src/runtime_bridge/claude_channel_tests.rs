use super::{w11_review_tests::Fixture, *};
use harness_providers::ClaudeChannel;

#[harness_fixture_test::test]
async fn claude_channel_defaults_to_sdk_and_persists_without_starting_a_cli() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    registry.set_claude_bridge(bridge.clone());
    assert_eq!(registry.claude_channel_get()["channel"], "sdk");
    assert!(registry.claude_channel_set(&f.admin, json!({"channel":"cli"})).is_err());
    assert_eq!(
        registry.claude_channel_set(&f.admin, json!({"channel":"sdk_harness"})).unwrap()["channel"],
        "sdk_harness"
    );
    assert_eq!(bridge.channel(), ClaudeChannel::SdkHarness);

    let reopened = ProviderRegistry::new(f.service.dispatcher.clone());
    reopened.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    reopened.set_store(f.service.store.clone());
    assert_eq!(reopened.claude_channel_get()["channel"], "sdk_harness");
    assert_eq!(
        reopened.claude_channel_set(&f.admin, json!({"channel":"interactive_cli"})).unwrap()["channel"],
        "interactive_cli"
    );
    assert!(!reopened.claude_bridge().unwrap().capabilities().supports_vision);
    assert_eq!(reopened.claude_channel_set(&f.admin, json!({"channel":"sdk"})).unwrap()["channel"], "sdk");
}
