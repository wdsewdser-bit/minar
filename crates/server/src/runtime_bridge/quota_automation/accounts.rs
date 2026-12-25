//! Which account pays for a request, and whether a notice still belongs to that account.

use super::*;

pub(super) fn claude_account(registry: &ProviderRegistry) -> Option<String> {
    if harness_providers::claude_bridge::claude_api_key_mode() {
        return None;
    }
    registry.claude_bridge().map(|b| {
        // The SDK choices share credentials; interactive CLI uses its own configuration.
        if b.channel() == harness_providers::ClaudeChannel::InteractiveCli { "claude:cli" } else { "claude:sdk" }.into()
    })
}

pub(super) fn gpt_account(registry: &ProviderRegistry) -> Option<String> {
    registry.chatgpt.current_account_key().map(|key| format!("gpt:{key}"))
}

pub(in crate::runtime_bridge) fn current_account(
    registry: &ProviderRegistry,
    provider: &str,
    model: &str,
) -> Option<String> {
    let entry = registry.get_provider(provider)?;
    match crate::usage::provider_class(&entry.kind) {
        "claude-bridge" => claude_account(registry),
        "gpt" => gpt_account(registry),
        "agy" => {
            registry.agy_bridge().map(|_| harness_providers::agy_bridge::bucket_for_model(model).as_str().to_owned())
        }
        _ => None,
    }
}

/// The bucket of `usage.get` that holds the readings of this account. An AGY account is named after its bucket.
pub(super) fn usage_bucket(account: &str) -> &str {
    if account.starts_with("claude:") {
        "claude:weekly"
    } else if account.starts_with("gpt:") {
        "gpt:subscription"
    } else {
        account
    }
}

pub(in crate::runtime_bridge) fn notification_session_route(
    store: &Store,
    sid: &str,
) -> Result<Option<(String, String)>> {
    Ok(store.read_with(|c| {
        let mut q = c.prepare(
            "SELECT COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id)
            FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
            WHERE s.id=?1",
        )?;
        let mut rows = q.query([sid])?;
        Ok(if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?)) } else { None })
    })?)
}

pub(in crate::runtime_bridge) fn has_quota_alternate(
    registry: &ProviderRegistry,
    provider: &str,
    account: &str,
) -> bool {
    if account.starts_with("agy:") {
        return is_agy_route(registry, provider) && registry.agy_accounts.can_rotate_to_another_account();
    }
    is_chatgpt_route(registry, provider, account) && registry.chatgpt.can_rotate_to_another_account()
}

pub(super) fn is_agy_route(registry: &ProviderRegistry, provider: &str) -> bool {
    registry.get_provider(provider).is_some_and(|entry| crate::usage::provider_class(&entry.kind) == "agy")
}

pub(super) fn is_chatgpt_route(registry: &ProviderRegistry, provider: &str, account: &str) -> bool {
    account.starts_with("gpt:")
        && registry.get_provider(provider).is_some_and(|entry| crate::usage::provider_class(&entry.kind) == "gpt")
}

pub(in crate::runtime_bridge) fn stale_chatgpt_wrap(registry: &ProviderRegistry, payload: &Value) -> bool {
    if notice_kind(payload) != Some("quota.wrap") {
        return false;
    }
    let (Some(provider), Some(account)) = (payload["provider_id"].as_str(), payload["quota_account"].as_str()) else {
        return false;
    };
    is_chatgpt_route(registry, provider, account) && gpt_account(registry).is_some_and(|active| active != account)
}

pub(in crate::runtime_bridge) fn route_matches(registry: &ProviderRegistry, payload: &Value) -> bool {
    if payload["persistent_handoff"].is_object() {
        return notice_kind(payload) == Some("quota.resume")
            && payload["provider_id"] == "chatgpt"
            && payload["model_id"] == harness_providers::chatgpt::persistent::MODEL
            && payload["quota_account"] == payload["persistent_handoff"]["to"]
            && persistent::target_ready(registry, payload);
    }
    match (payload["provider_id"].as_str(), payload["model_id"].as_str(), payload["quota_account"].as_str()) {
        (Some(provider), Some(model), Some(account)) => {
            if notice_kind(payload) == Some("quota.resume") && is_chatgpt_route(registry, provider, account) {
                registry.chatgpt.has_available_account()
            } else {
                current_account(registry, provider, model).as_deref() == Some(account)
            }
        }
        _ => false,
    }
}
