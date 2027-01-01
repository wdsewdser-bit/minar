//! What a step has to know before it starts: its route, its model and the limits of that model.

use super::*;
use crate::bridge_mcp::window::{AutoHandoff, AUTO_WAKE_KIND};
use rusqlite::OptionalExtension;

/// The registry as this step sees it. It is read once: a setting that changes later is for the next step.
pub(super) struct StepPlan {
    pub(super) entry: ProviderEntry,
    pub(super) channel: ChannelKind,
    /// Proves to the cache keeper that this very adapter prepared a request.
    pub(super) cache_registration: Arc<crate::cache_keepalive::ProviderRegistration>,
    /// The model id on the wire, which can carry the thinking level.
    pub(super) expanded_model: String,
    pub(super) window: context_usage::ResolvedContextWindow,
    pub(super) cap_table: harness_providers::CapabilityTable,
    pub(super) keeper_policy: harness_runtime::cache_keepalive::Policy,
    pub(super) claude_supports_effort: bool,
    pub(super) persistent: bool,
    /// Why the configured fallback answers instead of the main provider of the tier.
    pub(super) fallback_reason: Option<String>,
    /// This turn exists to open the next window of the session.
    pub(super) auto_handoff: Option<AutoHandoff>,
    /// The safety classifier blocked the last window: this request must open a new one.
    pub(super) safety_switch: bool,
    pub(super) store: Option<Store>,
    pub(super) dispatcher: Dispatcher,
    pub(super) live_states: Arc<Mutex<HashMap<String, Arc<Mutex<TurnLiveState>>>>>,
    pub(super) bridge_mcp: Arc<crate::bridge_mcp::BridgeMcpServer>,
    pub(super) catalog: Arc<crate::provider_catalog::Catalog>,
    pub(super) keeper: Arc<crate::cache_keepalive::State>,
    pub(super) keeper_http: Option<Arc<dyn harness_providers::keeper_http::KeeperHttpClient>>,
    pub(super) native_streams: Arc<harness_providers::keeper_http::NativeStreamTracker>,
    pub(super) claude_bridge: Option<Arc<ClaudeBridge>>,
    pub(super) agy_bridge: Option<Arc<AgyBridge>>,
    /// Only for its own channel: the first use after a change of the address builds it.
    pub(super) agy_gateway: Option<Arc<harness_providers::GeminiNativeProvider>>,
}

impl StepPlan {
    /// Settles the route of `request`, which can become the fallback route. An error means that the step must not start.
    pub(super) fn resolve(
        registry: &ProviderRegistry,
        request: &mut PreparedRequest,
        api_child: bool,
    ) -> StepResult<Self> {
        let persistent = request.thinking == ThinkingLevel::Persistent;
        if persistent
            && !(request.provider_id.as_str() == "chatgpt"
                && request.model_id == harness_providers::chatgpt::persistent::MODEL)
            && !registry.responses_persistent(request.provider_id.as_str(), &request.model_id)
        {
            return Err(ProviderError::CapabilityUnsupported {
                capability: "Persistent requires GPT-6.3 Astra on ChatGPT subscription or a Responses provider".into(),
            });
        }
        if registry.provider_deleted(request.provider_id.as_str()) {
            return Err(ProviderError::Transport {
                message: "The provider was deleted; choose another one (PROVIDER_DELETED_RESELECT)".into(),
                retryable: false,
            });
        }
        if request.provider_id.as_str() == "chatgpt" {
            withdraw_stale_wraps(registry, request, persistent);
        }
        let quota_notice = delivers_quota_notice(registry, request)?;
        let auto_handoff = requested_handoff(request, api_child)?;
        let fallback_reason = if persistent || api_child || quota_notice || auto_handoff.is_some() {
            None
        } else {
            take_fallback(registry, request)?
        };

        let safety_switch =
            registry.safety_window_switch.lock().expect("safety_window_switch").remove(request.session_id.as_str());
        let (entry, cache_registration) =
            registry.provider_registration(request.provider_id.as_str()).ok_or_else(|| {
                ProviderError::CapabilityUnsupported {
                    capability: format!("provider:{}", request.provider_id.as_str()),
                }
            })?;
        let capabilities = registry.capabilities();
        let window = capabilities.resolve_context_window(&entry.id, &request.model_id);
        let cap_table = capabilities.table;
        let expanded_model = if persistent && entry.kind == "responses" {
            // Persistent is a request-body effort, never an automatic alias downgrade.
            request.model_id.clone()
        } else {
            cap_table.expand_model(&entry.id, &entry.kind, &request.model_id, request.thinking)
        };
        let channel = channel_of_step(registry, &entry.kind, request);
        Ok(Self {
            keeper_policy: registry.keeper_policy_with(&cap_table, request),
            claude_supports_effort: channel.is_claude() && claude_supports_effort(registry, &entry, &expanded_model),
            agy_gateway: (channel == ChannelKind::AgyGateway).then(|| registry.agy_gateway()),
            entry,
            channel,
            cache_registration,
            expanded_model,
            window,
            cap_table,
            persistent,
            fallback_reason,
            auto_handoff,
            safety_switch,
            store: registry.store(),
            dispatcher: registry.dispatcher.clone(),
            live_states: Arc::clone(&registry.run_live_states),
            bridge_mcp: Arc::clone(&registry.bridge_mcp),
            catalog: Arc::clone(&registry.catalog),
            keeper: Arc::clone(&registry.cache_keepalive),
            keeper_http: registry.keeper_http(),
            native_streams: Arc::clone(&registry.native_stream_tracker),
            claude_bridge: registry.claude_bridge(),
            agy_bridge: registry.agy_bridge(),
        })
    }
}

/// The switches are read once per turn for AGY, so a loop of tools never changes its route.
fn channel_of_step(registry: &ProviderRegistry, kind: &str, request: &PreparedRequest) -> ChannelKind {
    let route_of_turn = || {
        let turns = registry.run_live_states.lock().expect("run_live");
        let turn = turns.get(request.run_id.as_str())?.lock().expect("live_state");
        turn.agy_gateway_route
    };
    if !is_agy_kind(kind) {
        return registry.channel_of(kind, None);
    }
    let agy_gateway = route_of_turn().unwrap_or_else(|| {
        let store = registry.store();
        store
            .is_some_and(|store| provider_registry::session_agy_gateway_from_store(&store, request.session_id.as_str()))
    });
    ChannelKind::of(kind, harness_types::ChannelSwitches { agy_gateway, ..Default::default() })
}

/// A wrap may already be in the history when the pool changes accounts. Its order to stop is replaced in this
/// request only: the stored history and what the user wrote stay as they are.
fn withdraw_stale_wraps(registry: &ProviderRegistry, request: &mut PreparedRequest, persistent: bool) {
    let has_other_account = |payload: &Value| {
        !persistent
            && quota_automation::QuotaAccount::of_notice(payload)
                .is_some_and(|account| quota_automation::has_quota_alternate(registry, "chatgpt", &account))
    };
    for message in request.messages.iter_mut().filter(|message| message.role == Role::User) {
        let before = message.native_items.len();
        message.native_items.retain(|item| {
            item.kind != "job_notification"
                || item.payload["kind"] != "quota.wrap"
                || !(quota_automation::stale_chatgpt_wrap(registry, &item.payload) || has_other_account(&item.payload))
        });
        if message.native_items.len() < before {
            message.blocks = vec![Block::Text {
                text: "[Harness] The notice to wrap up for the quota of the old ChatGPT account is withdrawn: another account has taken over or is available. Go on with the task from where it is now. There is no need to wait for the reset of the old account.".to_owned(),
            }];
        }
    }
}

/// The notification of the last user message that `matches`. The notes that Harness puts behind it do not count.
fn last_notification(request: &PreparedRequest, matches: impl Fn(&Value) -> bool) -> Option<&Value> {
    let by_harness = |block: &Block| matches!(block, Block::HarnessNote { .. });
    let mut from_user = request.messages.iter().filter(|message| message.role == Role::User);
    let last = from_user.rfind(|message| !message.blocks.iter().all(by_harness))?;
    let item = last.native_items.iter().find(|item| item.kind == "job_notification" && matches(&item.payload["kind"]));
    item.map(|item| &item.payload)
}

/// Whether this step carries a notice about a quota. One for another account or route is an error.
fn delivers_quota_notice(registry: &ProviderRegistry, request: &PreparedRequest) -> StepResult<bool> {
    let notice = last_notification(request, |kind| kind.as_str().is_some_and(|kind| kind.starts_with("quota.")));
    if notice.is_some_and(|payload| {
        !quota_automation::route_matches(registry, payload)
            || (payload["kind"] != "quota.resume" && payload["provider_id"] != request.provider_id.as_str())
    }) {
        return Err(ProviderError::AuthRequired {
            message:
                "The quota notice was not delivered: the subscription account or the route of the session has changed"
                    .into(),
        });
    }
    Ok(notice.is_some())
}

/// The handoff this turn was woken for. The bridge of the SDK opens the window in the conversation of the model that asked
/// for it, so that route must still be the route of the session. A window that the actor has opened fits every model.
fn requested_handoff(request: &PreparedRequest, api_child: bool) -> StepResult<Option<AutoHandoff>> {
    let Some(payload) = last_notification(request, |kind| kind == AUTO_WAKE_KIND) else {
        return Ok(None);
    };
    AutoHandoff::of(payload)
        .filter(|wake| {
            let same_route = wake.provider_id == request.provider_id.as_str() && wake.model_id == request.model_id;
            !api_child && (wake.by_actor || same_route)
        })
        .map(Some)
        .ok_or_else(|| ProviderError::Protocol { message: "Automatic handoff route changed".into() })
}

/// While the main provider of a tier is down, its configured fallback answers. Returns what to tell the user.
fn take_fallback(registry: &ProviderRegistry, request: &mut PreparedRequest) -> StepResult<Option<String>> {
    if !registry.catalog_definitely_unavailable(request.provider_id.as_str()) {
        return Ok(None);
    }
    let Some(store) = registry.store() else {
        return Ok(None);
    };
    // A pinned model may be the main model of a tier too. Only tier routing agrees to a fallback; a selection that
    // cannot be read counts as pinned.
    let explicit = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(settings_json,'$.explicit_model') IS NOT NULL FROM session WHERE id=?1",
                [request.session_id.as_str()],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .unwrap_or(true);
    if explicit {
        let message = format!(
            "The chosen model {}/{} is not available; check the provider or choose another model",
            request.provider_id, request.model_id
        );
        return Err(ProviderError::Transport { message, retryable: false });
    }
    let route: Option<(String, String, String, String, String)> = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT primary_provider_id,primary_model_id,fallback_provider_id,fallback_model_id,fallback_thinking FROM tier_binding WHERE tier=?1 AND ((scope='machine' AND owner_id='default') OR (scope='project' AND owner_id=(SELECT workspace_id FROM session WHERE id=?2))) AND fallback_provider_id IS NOT NULL ORDER BY CASE scope WHEN 'project' THEN 0 ELSE 1 END LIMIT 1",
                (request.tier.as_str(), request.session_id.as_str()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?)
        })
        .ok()
        .flatten();
    let Some((primary, model, provider, alternative, thinking)) = route else {
        return Ok(None);
    };
    if primary != request.provider_id.as_str()
        || model != request.model_id
        || registry.catalog_available(&provider) != Some(true)
    {
        return Ok(None);
    }
    let reason =
        format!("The main provider {primary} is not available; {provider} answers this turn with {alternative}");
    request.provider_id = ProviderId::new(provider);
    request.model_id = alternative;
    if let Ok(level) = parse_thinking(&thinking) {
        request.thinking = level;
    }
    Ok(Some(reason))
}

/// Whether the Claude model takes an effort level: what the account reported, else what is known about the model.
fn claude_supports_effort(registry: &ProviderRegistry, entry: &ProviderEntry, model: &str) -> bool {
    match registry.thinking_capability(&entry.id, model) {
        Some(capability) => capability["supports_effort"] == true,
        None => harness_providers::auto_effort::map_effort(&entry.kind, model, ThinkingLevel::High)
            .is_some_and(|level| level != ThinkingLevel::Off),
    }
}
