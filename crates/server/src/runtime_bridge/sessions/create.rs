//! session.create, and the title a session gets from its first message.

use super::*;
use harness_runtime::ResolvedModelTarget;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::{meta, StoreError};
use harness_types::auto_tier::AutoSelection;
use harness_types::ModelSelector;
use rusqlite::{OptionalExtension, Transaction};

/// The folder a session works in.
struct Workspace {
    id: String,
    display: String,
    key: String,
}

/// What the request says about the model, before the tiers are looked up.
struct FirstChoice {
    tier: Tier,
    ultra: bool,
    /// Sent with the request, or left by the last session.
    selection: Option<AutoSelection>,
    /// The tier is the one set for Ultra sessions, because the request names none.
    ultra_default: bool,
}

/// A checked session that only has to be stored.
struct NewSession {
    cmd: IdempotentCommand,
    id: String,
    operation_id: String,
    created_event_id: String,
    /// None for a session of an automation: nobody waits for it on a phone.
    listed_event_id: Option<String>,
    workspace: Workspace,
    title: String,
    policy_id: String,
    features: HarnessFeatures,
    tier: Tier,
    selector: ModelSelector,
    /// The model `selector` stands for now.
    target: ResolvedModelTarget,
    selection: AutoSelection,
    /// Whether the next session starts with this choice, too.
    keep_selection: bool,
    settings: Value,
    at_ms: i64,
}

impl RuntimeService {
    pub fn session_create(&self, device: &Device, params: Value) -> Result<Value> {
        self.create_session(device, params, None)
    }

    /// Creates a session, for an automation with its routes, its markers and its slots for subagents.
    pub(in crate::runtime_bridge) fn create_session(
        &self,
        device: &Device,
        mut params: Value,
        automation: Option<&automation::WorkflowAutomation>,
    ) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "session.create", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let workspace = self.requested_workspace(&params)?;
        let title = params["title"].as_str().unwrap_or("New Session").to_owned();
        let choice = self.first_choice(&mut params, automation.is_some())?;
        let policy_id = requested_policy(device, &params, automation.is_some())?;
        let features = self.first_features(&params)?;
        let id = format!("ses_{}", auth::random_secret()?);

        let mut tiers = self.load_tier_config(&id, choice.tier, Some(&workspace.id))?;
        let routed = match automation {
            Some(automation) => {
                let (main, child) = self.resolve_automation_routes(automation, &mut tiers)?;
                params["explicit_model"] = json!(format!("{}/{}", main.provider_id, main.model_id));
                params["thinking"] = json!(main.default_thinking);
                Some((automation, child))
            }
            None => None,
        };
        let tier = tiers.baseline_tier;
        let selector = parse_session_selector(&params, tier)?;
        let mut router = TierRouter::new(tiers).map_err(|_| Error::invalid())?;
        router.update_baseline(selector.clone()).map_err(|_| Error::invalid())?;
        let target = router.baseline().clone();
        if choice.ultra_default && target.thinking == ThinkingLevel::Persistent {
            return Err(Error::rpc(-32019, "PERSISTENT_REQUIRES_EXPLICIT_TIER"));
        }

        let session = NewSession {
            cmd,
            id,
            operation_id: format!("op_{}", auth::random_secret()?),
            created_event_id: format!("evt_{}", auth::random_secret()?),
            listed_event_id: match automation {
                Some(_) => None,
                None => Some(format!("evt_{}", auth::random_secret()?)),
            },
            workspace,
            title,
            policy_id,
            features,
            tier,
            settings: session_row_settings(&selector, choice.ultra, routed)?,
            selector,
            selection: choice.selection.unwrap_or_else(|| AutoSelection::manual(tier, target.thinking)),
            keep_selection: !choice.ultra_default && automation.is_none(),
            target,
            at_ms: auth::now_ms(),
        };
        let reply = self
            .dispatcher
            .commit(move |store| store.write_with(move |tx, _| session.write(tx)).map_err(Error::from))?;
        if let Some(id) = reply["session_id"].as_str() {
            self.ensure_session(id)?;
        }
        Ok(reply)
    }

    /// The request names a folder that exists, or the id of a workspace.
    fn requested_workspace(&self, params: &Value) -> Result<Workspace> {
        let named = |key: &str| params[key].as_str().map(str::trim).filter(|text| !text.is_empty());
        let (requested, root) = match named("workspace_path") {
            Some(path) => {
                let root = Self::validate_explicit_workspace_dir(path)?;
                (Self::display_workspace_path(&root), root)
            }
            None => {
                let id = named("workspace_id").ok_or_else(Error::invalid)?;
                (id.to_owned(), self.resolve_workspace_path(id)?)
            }
        };
        let key = root.to_string_lossy().to_lowercase();
        let known = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT id FROM workspace WHERE path_key = ?1 OR id = ?2 LIMIT 1")?;
            Ok(q.query_row((&key, &requested), |row| row.get::<_, String>(0)).optional()?)
        })?;
        Ok(Workspace { id: known.unwrap_or(requested), display: Self::display_workspace_path(&root), key })
    }

    /// Settles which tier the session starts on, and writes tier and thinking of an inherited choice into `params`.
    fn first_choice(&self, params: &mut Value, automation: bool) -> Result<FirstChoice> {
        let ultra = params.get("ultra").filter(|_| !automation);
        let ultra = ultra.map(|v| v.as_bool().ok_or_else(Error::invalid)).transpose()?.unwrap_or(false);
        let sent = params.get("auto_tier_selection").filter(|_| !automation).cloned();
        let sent = sent.map(serde_json::from_value::<AutoSelection>).transpose()?;
        // An ordinary session goes on with the last choice; an Ultra session has a default of its own.
        let names_a_model =
            ["baseline_tier", "thinking", "explicit_model"].iter().any(|key| params.get(*key).is_some());
        let inherits = !automation && !ultra && (params["inherit_auto_selection"] == true || !names_a_model);
        let selection = sent.or_else(|| inherits.then(|| auto_selection::last(&self.store)).flatten());
        let ultra_default = ultra && selection.is_none() && params["baseline_tier"].is_null();
        if let Some(selection) = &selection {
            params["baseline_tier"] = json!(selection.baseline_tier);
            params["thinking"] = json!(selection.baseline_thinking);
        } else if ultra_default {
            params["baseline_tier"] = json!(session_settings::ultra_default_tiers(&self.store)?.main);
        }
        let tier = parse_tier(params["baseline_tier"].as_str().unwrap_or("med"))?;
        Ok(FirstChoice { tier, ultra, selection, ultra_default })
    }

    /// The switches of the machine with the changes the request asks for.
    fn first_features(&self, params: &Value) -> Result<HarnessFeatures> {
        let mut features = self.load_features("machine", "default")?;
        // The machine's switch for turn quotas counts while a turn runs. A copy here would outlive the next change of it.
        features.enable_turn_quota = true;
        if let Some(changes) = params.get("features_override").filter(|v| !v.is_null()) {
            features.apply_patch(&serde_json::from_value::<HarnessFeaturesPatch>(changes.clone())?);
        }
        Ok(features)
    }
}

fn requested_policy(device: &Device, params: &Value, automation: bool) -> Result<String> {
    let name = match params.get("policy_id") {
        None | Some(Value::Null) => "default",
        Some(name) => name.as_str().ok_or_else(Error::invalid)?,
    };
    session_settings::known_policy(name)?;
    // Whoever set up the automation was allowed to manage this server; running it only takes the right to send.
    if !automation {
        session_settings::require_policy_scope(device, Some(name))?;
    }
    Ok(name.to_owned())
}

/// The settings of the session row: the choice of a model, and what the turns of an automation need to know about it.
fn session_row_settings(
    selector: &ModelSelector,
    ultra: bool,
    routed: Option<(&automation::WorkflowAutomation, TierBindingTarget)>,
) -> Result<Value> {
    let mut settings = serde_json::to_value(selector)?;
    settings["ultra"] = json!(ultra);
    if let Some((automation, child)) = routed {
        let origin = automation.origin_tag();
        settings["origin"] = json!(origin);
        settings["automation_id"] = json!(automation.id);
        settings["completion_markers"] = json!(automation.completion_markers);
        settings["child_override"] = json!(automation::ChildRouteOverride {
            target: child.clone(),
            slots: automation.subagent_slots.map(usize::from),
            label: Some(automation.name.clone()),
        });
        if origin == "auto_makefun" {
            // The place where versions before child_override look for the route.
            settings["makefun_child"] = json!(child);
        }
    }
    Ok(settings)
}

impl NewSession {
    /// Stores the session and what belongs to it. A repeat of the command writes nothing and gets the first reply.
    fn write(&self, tx: &Transaction<'_>) -> std::result::Result<Value, StoreError> {
        if let Some(reply) = query_dedupe_in_tx(tx, &self.cmd)? {
            return Ok(reply);
        }
        let workspace = &self.workspace;
        tx.execute(
            "INSERT OR IGNORE INTO workspace (id, path_display, path_key, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
            (&workspace.id, &workspace.display, &workspace.key, self.at_ms),
        )?;
        tx.execute("INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 0)", [&self.id])?;
        tx.execute(
            "INSERT INTO session (
                id, workspace_id, title, baseline_tier, active_tier,
                backend_id, model_id, features_json, policy_json, settings_json, current_thinking,
                state, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'idle', ?11, ?11)",
            (
                &self.id,
                &workspace.id,
                &self.title,
                self.tier.as_str(),
                self.target.provider_id.as_str(),
                &self.target.model_id,
                json!(self.features).to_string(),
                json!({ "policy_id": self.policy_id }).to_string(),
                self.settings.to_string(),
                self.target.thinking.as_str(),
                self.at_ms,
            ),
        )?;
        meta::set(tx, &format!("auto_selection:{}", self.id), &self.selection)?;
        if self.keep_selection {
            meta::set(tx, "auto_selection:last", &self.selection)?;
        }
        let created = append_in_tx(
            tx,
            &NewEvent {
                event_id: &self.created_event_id,
                stream_id: &self.id,
                kind: "session.created",
                at_ms: self.at_ms,
                operation_id: None,
                run_id: None,
                payload: &self.created(),
            },
        )?;
        let reply = json!({
            "session_id": self.id,
            "workspace_id": workspace.id,
            "workspace_path": workspace.display,
            "seq": created.seq.to_string(),
            "operation_id": self.operation_id,
        });
        insert_dedupe_in_tx(tx, &self.cmd, created.gseq, &reply.to_string())?;
        if let Some(event_id) = &self.listed_event_id {
            crate::replay::list_session_in_tx(tx, event_id, &self.id, &self.title, self.at_ms)?;
        }
        Ok(reply)
    }

    /// The payload of session.created.
    fn created(&self) -> Value {
        json!({
            "session_id": self.id,
            "workspace_id": self.workspace.id,
            "workspace_path": self.workspace.display,
            "title": self.title,
            "baseline_tier": self.tier.as_str(),
            "active_tier": self.tier.as_str(),
            "backend": self.target.provider_id.as_str(),
            "model": self.target.model_id,
            "explicit_model": self.selector.explicit_model,
            "thinking": self.target.thinking.as_str(),
            "features": self.features,
            "auto_tier_selection": self.selection,
            "ultra": self.settings["ultra"],
            "origin": self.settings["origin"],
            "policy_id": self.policy_id,
        })
    }
}

/// Whether a title is still the one a session gets when it is created. One rule for every client.
pub(in crate::runtime_bridge) fn is_placeholder_session_title(raw: &str) -> bool {
    let title = raw.trim();
    if title.is_empty() || title.eq_ignore_ascii_case("new session") || title == "新会话" {
        return true;
    }
    let rest = title.strip_prefix("会话").unwrap_or(title);
    let rest = rest.trim_start_matches(|c: char| c == '/' || c.is_whitespace());
    let rest = rest.strip_prefix("Session").unwrap_or(rest).trim();
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// The title of a session: the first line of its first message, 36 characters at most.
pub(in crate::runtime_bridge) fn derive_session_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(36).collect();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}
