//! Against the real command line tools and their accounts. Ignored, because they need a login and use quota:
//! set HARNESS_LIVE_TESTS=1, then cargo test --locked -p harness-cli --test it -- --ignored --nocapture live::

mod agy;
mod channels;
mod claude;
#[cfg(windows)]
mod shutdown;

use harness_cli::config::{AppConfig, ProviderConfig};

/// Every tier uses this model of the only provider.
fn config(provider: &str, model: &str) -> AppConfig {
    // So that a run of all ignored tests uses no quota by accident.
    assert_eq!(std::env::var("HARNESS_LIVE_TESTS").as_deref(), Ok("1"), "set HARNESS_LIVE_TESTS=1 to use quota");
    let only = ProviderConfig {
        id: provider.to_owned(),
        kind: provider.to_owned(),
        base_url: format!("cli://{provider}"),
        api_key_env: String::new(),
        models: vec![model.to_owned()],
        ..ProviderConfig::default()
    };
    let mut config = AppConfig { providers: vec![only], ..AppConfig::default() };
    let tiers = &mut config.tiers;
    for tier in [&mut tiers.low, &mut tiers.med, &mut tiers.high, &mut tiers.xhigh] {
        tier.primary.provider_id = provider.to_owned();
        tier.primary.model_id = model.to_owned();
    }
    config
}
