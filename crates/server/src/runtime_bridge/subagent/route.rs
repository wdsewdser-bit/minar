//! The provider and model of a child, what it takes over from its parent, and its team card.

use super::plan::Plan;
use super::prompt::{build_fork_user_prompt, post_seal_ledger_notes};
use super::*;
use harness_store::team::{TeamAcceptance, TeamCardSpec};

/// Why a delegation ends before its child exists.
pub(super) enum Halt {
    /// The request does not fit. Only the caller hears about it.
    Refused(String),
    /// There is no route for the child. The delegation gets its events and a failed card.
    Failed(String),
}

impl From<String> for Halt {
    fn from(reason: String) -> Self {
        Self::Refused(reason)
    }
}

impl From<&str> for Halt {
    fn from(reason: &str) -> Self {
        Self::Refused(reason.to_owned())
    }
}

pub(super) struct Route {
    pub registry: Arc<ProviderRegistry>,
    pub provider_id: String,
    pub model_id: String,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    /// The task as the child reads it.
    pub brief: String,
    pub context: &'static str,
    pub context_fallback_reason: Option<String>,
    pub fork: Option<Fork>,
    /// The kind of the card, new or inherited by a resume.
    pub team_kind: Option<TeamKind>,
    pub team: Option<TeamCardSpec>,
}

/// The prompt of the parent, which a forked child continues word for word.
pub(super) struct Fork {
    pub prefix: (Vec<String>, Value),
    pub catalog: Option<crate::bridge_mcp::PinnedBridgeCatalog>,
}

impl SessionToolRunner {
    /// Reads the database and the files of a team card: not on an async worker.
    pub(super) fn route_child(&self, plan: &Plan, background: bool) -> std::result::Result<Route, Halt> {
        let target = self.child_target(plan).map_err(Halt::Failed)?;
        let registry =
            self.child_registry().ok_or_else(|| Halt::Failed("No backend is set up for subagents".into()))?;
        let request = &plan.request;
        if request.automatic && request.thinking == Some(ThinkingLevel::Persistent) {
            return Err("Automatic child cannot request Persistent".into());
        }
        // A resumed card stays with the provider that holds its conversation.
        let card_provider =
            plan.resumed.as_ref().filter(|_| plan.resumed_kind.is_some()).map(|child| &child.provider_id);
        if request.explicit_tier && card_provider.is_some_and(|provider| *provider != target.provider_id.as_str()) {
            return Err("Cannot resume a team card on a tier bound to another provider; choose a tier on the original provider or dispatch fresh".into());
        }
        let mut route = Route {
            provider_id: target.provider_id.to_string(),
            model_id: target.model_id,
            tier: plan.tier,
            thinking: request.thinking.unwrap_or(target.default_thinking),
            brief: plan.brief.clone(),
            context: if plan.resumed.is_some() { "resume" } else { "fresh" },
            context_fallback_reason: None,
            fork: None,
            team_kind: plan.resumed_kind,
            team: None,
            registry,
        };
        let forks = plan.resumed.is_none() && plan.context == "fork";
        match plan.parent.as_ref().filter(|parent| forks && parent.supports_fork) {
            Some(parent) => {
                let notes = post_seal_ledger_notes(&self.store, &self.session_id, parent.sealed_at_ms);
                route.provider_id = parent.provider_id.clone();
                route.model_id = parent.model_id.clone();
                route.tier = parent.tier;
                route.thinking = parent.thinking;
                route.brief = build_fork_user_prompt(&notes, &plan.brief);
                route.context = "fork";
                if parent.thinking == ThinkingLevel::Persistent {
                    if let Some(deadline) = route.registry.chatgpt.persistent_fork_deadline(parent.run_id.as_str()) {
                        route.brief = format!("{deadline}\n\n{}", route.brief);
                    }
                }
                route.fork = Some(Fork {
                    prefix: (parent.system_layers.clone(), parent.tools_schema.clone()),
                    catalog: parent.catalog.clone(),
                });
            }
            None => {
                if forks {
                    let reason = match &plan.parent {
                        Some(parent) => parent.fallback_reason.as_deref().unwrap_or("channel_fork_unsupported"),
                        None => "parent_context_unavailable",
                    };
                    route.context_fallback_reason = Some(reason.to_owned());
                }
                if let Some(model) = &request.model {
                    (route.provider_id, route.model_id) =
                        resolve_subagent_model(&route.registry, &route.provider_id, model)?;
                }
            }
        }
        let runs = can_run(&route.registry, &route.provider_id, &self.session_id);
        let not_ready =
            || format!("The provider '{}' cannot run a child now; choose another tier or model", route.provider_id);
        if let Some(provider) = card_provider {
            if *provider != route.provider_id {
                return Err("Cannot change provider when resuming a team card; choose a tier on the original provider or dispatch fresh".into());
            }
            if !runs {
                return Err(not_ready().into());
            }
            if !background {
                return Err("Resume a team card as a background child".into());
            }
        }
        let team_root = plan.ultra_root && route.registry.bridge_mcp().has_team_root(&self.session_id);
        let kind = plan
            .fresh_kind
            .or_else(|| (plan.review_lens && team_root && background && runs).then_some(TeamKind::Review));
        if let Some(kind) = kind {
            if !runs {
                return Err(not_ready().into());
            }
            if !(self.leads_a_team() || team_root)
                || !background
                || plan.context != "fresh"
                || (request.perspective.is_some() && kind != TeamKind::Review)
            {
                return Err("Team cards require a background fresh child; perspective requires kind:review".into());
            }
            route.team = Some(self.team_card(plan, kind)?);
            route.team_kind = Some(kind);
        }
        Ok(route)
    }

    /// The route before the caller's own model and before a fork: pinned, that of the last run, or that of the tier.
    fn child_target(&self, plan: &Plan) -> std::result::Result<TierBindingTarget, String> {
        if let Some(pinned) = &self.child_override {
            return Ok(pinned.target.clone());
        }
        let last = plan
            .resumed
            .as_ref()
            .filter(|child| !plan.request.explicit_tier && !child.provider_id.is_empty() && !child.model_id.is_empty());
        if let Some(child) = last {
            return Ok(TierBindingTarget {
                provider_id: ProviderId::new(&child.provider_id),
                model_id: child.model_id.clone(),
                default_thinking: child.thinking,
            });
        }
        let bound = session_settings::tier_target(&self.store, plan.tier, &self.workspace_id);
        let target = bound.map_err(|error| error.to_string())?.ok_or_else(|| {
            format!("no model is bound to the tier '{}'; choose one in the settings", tier_to_str(plan.tier))
        })?;
        if target.default_thinking == ThinkingLevel::Persistent
            && plan.request.thinking.is_none()
            && (!plan.request.explicit_tier || plan.request.automatic)
        {
            return Err("Persistent tier requires explicit tier selection for a fresh child".into());
        }
        Ok(target)
    }

    fn team_card(&self, plan: &Plan, kind: TeamKind) -> std::result::Result<TeamCardSpec, String> {
        let empty = json!({});
        let card = plan.request.input.get("team_card").unwrap_or(&empty);
        let spec = crate::bridge_mcp::team::card_spec(&plan.request.task, card, &self.workspace_root)?;
        if let Some(TeamAcceptance::NamedTest { exact_pytest, .. }) = &spec.acceptance {
            if kind == TeamKind::Lead && exact_pytest.is_some() {
                return Err("Exact pytest acceptance requires a non-lead card; leads can have still-running member writes after their turn".into());
            }
            if plan.readonly {
                return Err("Named test cards must allow host bash; use allow_write:true".into());
            }
        }
        Ok(spec)
    }
}

/// Whether the children that `parent` starts on this provider can run at all, which a team card needs.
fn can_run(registry: &ProviderRegistry, provider: &str, parent: &str) -> bool {
    use harness_types::ChannelKind;
    registry.get_provider(provider).is_some_and(|entry| match registry.channel_of(&entry.kind, Some(parent)) {
        ChannelKind::ClaudeSdk | ChannelKind::ClaudeInteractive => registry.claude_bridge().is_some(),
        ChannelKind::AgyCli => registry.agy_bridge().is_some(),
        ChannelKind::AgyGateway => true,
        ChannelKind::Anthropic | ChannelKind::Responses | ChannelKind::Chat | ChannelKind::ChatGpt => {
            entry.provider.is_some()
        }
    })
}

fn resolve_subagent_model(
    registry: &ProviderRegistry,
    bound_provider: &str,
    requested: &str,
) -> std::result::Result<(String, String), String> {
    let (provider, model) = requested.split_once('/').map_or((None, requested), |(pid, mid)| (Some(pid), mid));
    let mut matches = Vec::new();
    let mut examples = Vec::new();
    for entry in registry.list_entries() {
        let pid = entry.id.as_str();
        if registry.catalog_definitely_unavailable(pid) {
            continue;
        }
        // The UI pool folds effort variants. Keep exact wire IDs (e.g. AGY -low) valid too.
        let state = registry.catalog.state_of(pid);
        let discovered =
            state.as_ref().and_then(|s| s["models"].as_array()).into_iter().flatten().filter_map(Value::as_str);
        let mut ids = entry.models.iter().map(String::as_str).chain(discovered);
        let offered = ids.any(|id| id == model || harness_providers::fold_model_id(id) == model);
        if !offered || provider.is_some_and(|p| p != pid) || !registry.model_enabled(pid, model) {
            if examples.len() < 5 {
                if let Some(id) = entry.models.iter().find(|id| registry.model_enabled(pid, id)) {
                    examples.push(format!("{pid}/{id}"));
                }
            }
            continue;
        }
        if provider.is_some() || pid == bound_provider {
            return Ok((pid.to_owned(), model.to_owned()));
        }
        matches.push((entry.id, matches!(entry.kind.as_str(), "claude" | "claude-bridge")));
    }
    // Several providers offer it: a single native Claude channel wins (relays stay explicit).
    let native: Vec<String> = matches.iter().filter(|(_, n)| *n).map(|(p, _)| p.clone()).collect();
    let matches: Vec<String> = if native.len() == 1 { native } else { matches.into_iter().map(|(p, _)| p).collect() };
    match matches.as_slice() {
        [pid] => Ok((pid.clone(), model.to_owned())),
        [] => {
            let hint =
                if examples.is_empty() { "enable a provider and model first".to_owned() } else { examples.join(", ") };
            Err(format!("Unknown or unavailable subagent model '{requested}'. Use provider/model: {hint}"))
        }
        _ => {
            let choices = matches.iter().map(|pid| format!("{pid}/{model}")).collect::<Vec<_>>().join(", ");
            Err(format!("Ambiguous subagent model '{requested}'. Choose provider/model: {choices}"))
        }
    }
}
