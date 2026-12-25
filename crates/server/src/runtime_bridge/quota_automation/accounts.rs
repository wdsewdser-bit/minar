//! Which account pays for a request, and whether a notice still belongs to that account.

use super::*;

/// The account whose quota a request uses up.
///
/// Its text form is stored in `quota_wait`, in `quota_notice` and in the payloads of notices: it must not change.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::runtime_bridge) enum QuotaAccount {
    /// All channels that run on the Agent SDK share one login.
    ClaudeSdk,
    /// The interactive CLI has a configuration of its own.
    ClaudeCli,
    /// A ChatGPT subscription, by its key in the account pool.
    Gpt(String),
    /// AGY counts the Gemini models and the others separately.
    AgyGemini,
    AgyArgon,
}

impl QuotaAccount {
    /// The account that the payload of a notice names.
    pub(in crate::runtime_bridge) fn of_notice(payload: &Value) -> Option<Self> {
        payload["quota_account"].as_str()?.parse().ok()
    }

    /// The bucket of `usage.get` that holds the readings of this account.
    pub(super) fn usage_bucket(&self) -> &'static str {
        match self {
            Self::ClaudeSdk | Self::ClaudeCli => "claude:weekly",
            Self::Gpt(_) => "gpt:subscription",
            Self::AgyGemini => "agy:gemini",
            Self::AgyArgon => "agy:argon",
        }
    }
}

impl std::fmt::Display for QuotaAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ClaudeSdk => "claude:sdk",
            Self::ClaudeCli => "claude:cli",
            Self::Gpt(key) => return write!(f, "gpt:{key}"),
            Self::AgyGemini => "agy:gemini",
            Self::AgyArgon => "agy:argon",
        })
    }
}

impl std::str::FromStr for QuotaAccount {
    type Err = ();

    fn from_str(text: &str) -> std::result::Result<Self, ()> {
        Ok(match text {
            "claude:sdk" => Self::ClaudeSdk,
            "claude:cli" => Self::ClaudeCli,
            "agy:gemini" => Self::AgyGemini,
            "agy:argon" => Self::AgyArgon,
            _ => Self::Gpt(text.strip_prefix("gpt:").ok_or(())?.to_owned()),
        })
    }
}

impl serde::Serialize for QuotaAccount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl rusqlite::ToSql for QuotaAccount {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

pub(super) fn claude_account(registry: &ProviderRegistry) -> Option<QuotaAccount> {
    if harness_providers::claude_bridge::claude_api_key_mode() {
        return None;
    }
    registry.claude_bridge().map(|bridge| match bridge.channel() {
        harness_providers::ClaudeChannel::InteractiveCli => QuotaAccount::ClaudeCli,
        _ => QuotaAccount::ClaudeSdk,
    })
}

pub(super) fn gpt_account(registry: &ProviderRegistry) -> Option<QuotaAccount> {
    registry.chatgpt.current_account_key().map(QuotaAccount::Gpt)
}

pub(in crate::runtime_bridge) fn current_account(
    registry: &ProviderRegistry,
    provider: &str,
    model: &str,
) -> Option<QuotaAccount> {
    match provider_class(registry, provider)? {
        "claude-bridge" => claude_account(registry),
        "gpt" => gpt_account(registry),
        "agy" => {
            registry.agy_bridge()?;
            harness_providers::agy_bridge::bucket_for_model(model).as_str().parse().ok()
        }
        _ => None,
    }
}

fn provider_class(registry: &ProviderRegistry, provider: &str) -> Option<&'static str> {
    registry.get_provider(provider).map(|entry| crate::usage::provider_class(&entry.kind))
}

pub(super) fn is_agy_route(registry: &ProviderRegistry, provider: &str) -> bool {
    provider_class(registry, provider) == Some("agy")
}

pub(super) fn is_chatgpt_route(registry: &ProviderRegistry, provider: &str, account: &QuotaAccount) -> bool {
    matches!(account, QuotaAccount::Gpt(_)) && provider_class(registry, provider) == Some("gpt")
}

/// Whether the pool can go on with another account when this one is used up.
pub(in crate::runtime_bridge) fn has_quota_alternate(
    registry: &ProviderRegistry,
    provider: &str,
    account: &QuotaAccount,
) -> bool {
    match account {
        QuotaAccount::AgyGemini | QuotaAccount::AgyArgon => {
            is_agy_route(registry, provider) && registry.agy_accounts.can_rotate_to_another_account()
        }
        _ => is_chatgpt_route(registry, provider, account) && registry.chatgpt.can_rotate_to_another_account(),
    }
}

/// The provider and model of the running turn, or of the session settings between turns.
pub(in crate::runtime_bridge) fn notification_session_route(
    store: &Store,
    sid: &str,
) -> Result<Option<(String, String)>> {
    use rusqlite::OptionalExtension;
    Ok(store.read_with(|c| {
        Ok(c.query_row(
            "SELECT COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id)
            FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
            WHERE s.id=?1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
    })?)
}

/// A notice to wrap up for a ChatGPT account that is no longer the one in use.
pub(in crate::runtime_bridge) fn stale_chatgpt_wrap(registry: &ProviderRegistry, payload: &Value) -> bool {
    if notice_kind(payload) != Some("quota.wrap") {
        return false;
    }
    let (Some(provider), Some(account)) = (payload["provider_id"].as_str(), QuotaAccount::of_notice(payload)) else {
        return false;
    };
    is_chatgpt_route(registry, provider, &account) && gpt_account(registry).is_some_and(|active| active != account)
}

/// Whether a request sent now would spend the account that the notice is about.
pub(in crate::runtime_bridge) fn route_matches(registry: &ProviderRegistry, payload: &Value) -> bool {
    if payload["persistent_handoff"].is_object() {
        return notice_kind(payload) == Some("quota.resume")
            && payload["provider_id"] == "chatgpt"
            && payload["model_id"] == harness_providers::chatgpt::persistent::MODEL
            && payload["quota_account"] == payload["persistent_handoff"]["to"]
            && persistent::target_ready(registry, payload);
    }
    let (Some(provider), Some(model), Some(account)) =
        (payload["provider_id"].as_str(), payload["model_id"].as_str(), QuotaAccount::of_notice(payload))
    else {
        return false;
    };
    // Any account of the pool can take up work again after a reset.
    if notice_kind(payload) == Some("quota.resume") && is_chatgpt_route(registry, provider, &account) {
        return registry.chatgpt.has_available_account();
    }
    current_account(registry, provider, model) == Some(account)
}
