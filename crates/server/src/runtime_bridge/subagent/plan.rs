//! What a delegation will do, decided from the request, the stored children and the session.
//! Nothing is started or written here.

use super::request::Request;
use super::*;
use crate::cache_keepalive::ParentTurnSnapshot;

pub(super) struct Plan {
    pub request: Request,
    pub child_id: String,
    pub name: String,
    pub resumed: Option<sessions::ResumableChild>,
    /// The card kind that a resumed child already has.
    pub resumed_kind: Option<TeamKind>,
    /// The card kind asked for a new child.
    pub fresh_kind: Option<TeamKind>,
    /// The child has no session row yet: it is new, or from before children had one.
    pub insert_row: bool,
    pub ultra_root: bool,
    /// A review of the main Ultra session. It gets a card without asking for one.
    pub review_lens: bool,
    pub tier: Tier,
    pub context: &'static str,
    /// The last prompt of this session, for a fork.
    pub parent: Option<ParentTurnSnapshot>,
    pub brief: String,
    pub readonly: bool,
    pub trigger: String,
    pub trigger_reason: Option<String>,
    pub timeout: Duration,
}

impl Plan {
    pub fn resumes(&self) -> bool {
        self.resumed.is_some()
    }
}

impl SessionToolRunner {
    pub(super) fn leads_a_team(&self) -> bool {
        self.api_child.as_ref().is_some_and(|child| child.team_lead)
    }

    pub(super) fn child_registry(&self) -> Option<Arc<ProviderRegistry>> {
        self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade)
    }

    /// Reads the database and the files that the task names: not on an async worker.
    pub(super) fn plan_delegation(&self, request: Request, call: &CallId) -> std::result::Result<Plan, String> {
        let (input, lead) = (&request.input, self.leads_a_team());
        let resumed = match &request.resume {
            Some(selector) => Some(self.resumable_child(selector)?),
            None => None,
        };
        let card_asked = request.kind.is_some() || input.get("team_card").is_some();
        if resumed.is_some() && card_asked {
            return Err("Resume inherits the existing card; omit kind and team_card".into());
        }
        let resumed_kind = match &resumed {
            Some(child) => self
                .store
                .read_with(|db| harness_store::team::kind_for_card(db, &child.child_id))
                .map_err(|error| error.to_string())?,
            None => None,
        };
        let review = request.perspective.is_some();
        let fresh_kind = (resumed.is_none() && (lead || card_asked))
            .then(|| request.kind.unwrap_or(if review { TeamKind::Review } else { TeamKind::OneShot }));
        if lead && !matches!(fresh_kind.or(resumed_kind), Some(TeamKind::OneShot | TeamKind::Resident)) {
            return Err("A lead can dispatch or resume only its one_shot or resident members".into());
        }
        if fresh_kind == Some(TeamKind::Resident) && !lead {
            return Err("Only an active lead can dispatch a resident".into());
        }
        if let Some(child) = resumed.as_ref().filter(|_| resumed_kind == Some(TeamKind::Resident)) {
            self.check_resident(&child.child_id, &request)?;
        }
        let (context, parent) = self.starting_context(&request)?;
        let resumed_id = resumed.as_ref().map(|child| child.child_id.as_str());
        let brief = request.task.clone() + &self.file_anchors_from_input(input);
        let brief = self.with_rollover_context(brief, resumed_id, input["done_when"].as_str());
        let brief = match request.perspective {
            Some(perspective) => harness_context::sandwich::build_review_subagent_brief(&brief, perspective),
            None => brief,
        };
        let read_only_lead = lead && self.readonly_tool_access.is_some();
        let allow_write = input["allow_write"].as_bool();
        if read_only_lead && allow_write == Some(true) {
            return Err("A read-only lead cannot dispatch a writable member".into());
        }
        let last_readonly = resumed.as_ref().is_some_and(|child| child.readonly);
        let readonly = read_only_lead || request.automatic || allow_write.map_or(last_readonly, |write| !write);
        let trigger = input["trigger"].as_str().unwrap_or(if request.automatic { "anti_slump" } else { "manual" });
        let given = |key: &str| input[key].as_str().map(str::to_owned);
        let trigger_reason = given("trigger_reason").or_else(|| {
            if request.automatic {
                return Some("Several tools failed in a row: a read-only diagnosis was started".to_owned());
            }
            given("rationale").or_else(|| resumed.as_ref().and_then(|child| child.trigger_reason.clone()))
        });
        let insert_row = resumed.as_ref().is_none_or(|child| child.parent_session_id.is_none());
        let child_id = resumed_id.map_or_else(|| self.new_child_id(call), str::to_owned);
        let name =
            if resumed.is_some() && insert_row { sessions::legacy_child_name(&child_id) } else { request.name.clone() };
        let ultra_root = !self.is_subagent
            && (fresh_kind.is_some() || review)
            && crate::bridge_mcp::team::ultra_enabled(&self.store, &self.session_id);
        if fresh_kind.is_some() && !lead && !ultra_root {
            return Err("Team cards require an Ultra root or active lead".into());
        }
        let review_lens = resumed.is_none() && ultra_root && review && context == "fresh";
        let tier = if request.explicit_tier {
            request.tier
        } else if let Some(child) = &resumed {
            child.tier
        } else if let Some(kind) = fresh_kind.or(review_lens.then_some(TeamKind::Review)) {
            let defaults = session_settings::ultra_default_tiers(&self.store).map_err(|error| error.to_string())?;
            match kind {
                TeamKind::Lead => defaults.lead,
                TeamKind::OneShot => defaults.one_shot,
                TeamKind::Resident => defaults.resident,
                TeamKind::Review => defaults.review,
            }
        } else {
            request.tier
        };
        Ok(Plan {
            child_id,
            name,
            resumed_kind,
            fresh_kind,
            insert_row,
            ultra_root,
            review_lens,
            tier,
            context,
            parent,
            brief,
            readonly,
            trigger: trigger.to_owned(),
            trigger_reason,
            timeout: self.child_timeout(&request),
            resumed,
            request,
        })
    }

    fn resumable_child(&self, selector: &str) -> std::result::Result<sessions::ResumableChild, String> {
        let child = sessions::lookup_resumable_child(&self.store, &self.session_id, selector)?;
        let running = self.child_registry().is_some_and(|registry| {
            registry.subagent_runs.lock().expect("subagent runs").contains_key(&child.child_id)
        });
        if running {
            return Err(format!("SUBAGENT_STILL_RUNNING: subagent '{selector}' is still running"));
        }
        Ok(child)
    }

    /// A resident continues where it is, as long as its lead has work for it.
    fn check_resident(&self, child: &str, request: &Request) -> std::result::Result<(), String> {
        let phase = self.store.read_with(|db| harness_store::team::resident_phase(db, child));
        if phase.map_err(|error| error.to_string())?.as_deref() == Some("released") {
            return Err(
                "This resident was released when its lead was accepted or stopped; dispatch a fresh resident".into()
            );
        }
        if request.explicit_tier || request.model.is_some() || request.thinking.is_some() {
            return Err("A resident resumes on its last route; omit tier, preset, model and thinking".into());
        }
        Ok(())
    }

    /// The context a new child starts with. A fork takes over the last prompt of this session, and with it the route.
    fn starting_context(
        &self,
        request: &Request,
    ) -> std::result::Result<(&'static str, Option<ParentTurnSnapshot>), String> {
        if request.resume.is_some() || request.context != "fork" {
            return Ok((request.context, None));
        }
        let parent = self.child_registry().and_then(|registry| {
            registry.cache_keepalive.parents.lock().expect("cache parents").get(&self.session_id).cloned()
        });
        let Some(parent) = parent else { return Ok(("fork", None)) };
        if let Some(pinned) = &self.child_override {
            let target = &pinned.target;
            if parent.provider_id != target.provider_id.as_str()
                || parent.model_id != target.model_id
                || parent.thinking != target.default_thinking
            {
                return Ok(("fresh", None));
            }
        }
        if parent.supports_fork {
            let qualified = format!("{}/{}", parent.provider_id, parent.model_id);
            let mut conflicts = Vec::new();
            if request.explicit_tier && request.tier != parent.tier {
                conflicts.push("tier");
            }
            if request.model.as_ref().is_some_and(|model| *model != parent.model_id && *model != qualified) {
                conflicts.push("model");
            }
            if request.thinking.is_some_and(|thinking| thinking != parent.thinking) {
                conflicts.push("thinking");
            }
            if !conflicts.is_empty() {
                return Err(format!("subagent context=fork inherits the parent route; conflicting {}. Use context=fresh to override it.", conflicts.join(", ")));
            }
        }
        Ok(("fork", Some(parent)))
    }

    fn child_timeout(&self, request: &Request) -> Duration {
        let asked = request.input["timeout_ms"].as_u64();
        #[cfg(test)]
        let asked = self.subagent_timeout_override_ms.lock().expect("timeout override").or(asked);
        let (default, longest) = if request.automatic { (60_000, 120_000) } else { (600_000, 3_600_000) };
        Duration::from_millis(asked.unwrap_or(default).clamp(100, longest))
    }

    fn new_child_id(&self, call: &CallId) -> String {
        let suffix = auth::random_secret().unwrap_or_else(|error| {
            eprintln!("subagent invocation id generation failed for {call}: {error}");
            format!("{call}-{}", auth::now_ms())
        });
        format!("{}-subagent-{suffix}", self.session_id)
    }

    fn file_anchors_from_input(&self, input: &Value) -> String {
        let Some(files) = input.get("files").and_then(Value::as_array) else {
            return String::new();
        };
        let mut sections = Vec::new();
        for item in files.iter().take(8) {
            let Some(path) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let excerpt = harness_tools::files::read_file(
                &self.workspace_root,
                path,
                harness_tools::files::ReadOptions { start: Some(1), end: Some(40), ..Default::default() },
            )
            .map(|r| format!("{path} rev={}\n{}", r.rev_short, bounded(&r.content, 1600)))
            .unwrap_or_else(|e| format!("{path}: unavailable ({e})"));
            sections.push(excerpt);
        }
        if sections.is_empty() {
            String::new()
        } else {
            format!("\n\nRequested file anchors:\n{}", sections.join("\n"))
        }
    }
}
