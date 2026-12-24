//! session.update: changes the title, model, policy, features or archive state of one session.

use super::*;
use harness_runtime::ResolvedModelTarget;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::{meta, StoreError};
use harness_types::auto_tier::AutoSelection;
use harness_types::ModelSelector;
use rusqlite::{OptionalExtension, Transaction};

mod patch;
use patch::SessionPatch;

/// A checked request.
struct Request {
    cmd: IdempotentCommand,
    session_id: String,
    /// The state of the session that the client has seen. `None` when it has been compared before the session was
    /// brought to rest, which adds events of its own.
    expected_seq: Option<u64>,
    device: Device,
    /// The patch as the client has sent it.
    patch: Value,
    event_id: String,
    now: i64,
}

/// What a request leads to. Planned before anything is written.
struct Update {
    patch: SessionPatch,
    /// The automatic choice of tier and thinking level, and whether it differs from the one before.
    selection: Option<(AutoSelection, bool)>,
    model: Option<ModelChange>,
    features: Option<HarnessFeatures>,
}

struct ModelChange {
    selector: ModelSelector,
    target: ResolvedModelTarget,
    changed: bool,
}

impl RuntimeService {
    /// The stored model choice of a session that runs on `tier`.
    pub(in crate::runtime_bridge) fn session_selector(&self, session_id: &str, tier: Tier) -> Result<ModelSelector> {
        let settings: String = self.store.read_with(|c| {
            Ok(c.query_row("SELECT settings_json FROM session WHERE id=?1", [session_id], |r| r.get(0))?)
        })?;
        parse_session_selector(&serde_json::from_str(&settings)?, tier)
    }

    pub async fn session_update(&self, device: &Device, params: Value) -> Result<Value> {
        let raw = params.get("patch").ok_or_else(Error::invalid)?;
        let patch = SessionPatch::parse(raw)?;
        patch.require_scope(device)?;
        let cmd = parse_idempotent_command(device, "session.update", &params)?;
        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let expected_seq = cmd.expected_seq.ok_or_else(Error::invalid)?;
        if sessions::is_child_session(&self.store, &session_id)? {
            return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
        }

        let hold = if patch.archived == Some(true) {
            self.bring_to_rest(&session_id, Some(expected_seq)).await
        } else {
            self.hold_settings(&session_id, expected_seq).await
        };
        // A repeated request finds the session changed, and gets the answer of the first one.
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let hold = hold?;

        if patch.session_constraint.is_some() {
            if sessions::is_archived(&self.store, &session_id)? {
                return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
            }
            self.require_idle(&session_id).await?;
        }
        let selection = self.plan_selection(&session_id, &patch)?;
        let actor =
            if patch.chooses_model() { Some(self.ensure_session(&session_id)?) } else { self.live_handle(&session_id) };
        let model = self.plan_model(&session_id, &patch)?;
        let features = self.plan_features(&session_id, &patch)?;

        let request = Request {
            cmd,
            session_id: session_id.clone(),
            expected_seq: hold.expected_seq,
            device: device.clone(),
            patch: raw.clone(),
            event_id: format!("evt_{}", auth::random_secret()?),
            now: auth::now_ms(),
        };
        let update = Arc::new(Update { patch, selection, model, features });
        let written = Arc::clone(&update);
        let (reply, family) = self
            .dispatcher
            .commit(move |store| store.write_with(move |tx, _| written.write(tx, request)).map_err(Error::from))?;

        self.apply_update(&session_id, &update, actor).await?;
        match update.patch.archived {
            Some(true) => {
                for id in &family {
                    self.retire_session_runtime(id).await;
                }
            }
            Some(false) => {
                // Archiving took the actor and the tool credentials away. This registers the session again.
                self.ensure_session(&session_id)?;
                self.registry.agy_mcp().wake_jobs(&session_id);
            }
            None => {}
        }
        Ok(reply)
    }

    /// A concrete tier or thinking level ends the automatic choice and is what the session goes back to.
    fn plan_selection(&self, session_id: &str, patch: &SessionPatch) -> Result<Option<(AutoSelection, bool)>> {
        if !patch.chooses_model() && patch.auto_tier_selection.is_none() {
            return Ok(None);
        }
        let previous = auto_selection::load(&self.store, session_id).ok_or_else(Error::not_found)?;
        let mut selection = patch.auto_tier_selection.clone().unwrap_or_else(|| previous.clone());
        if let Some(tier) = patch.baseline_tier {
            selection.baseline_tier = tier;
        }
        if let Some(Some(thinking)) = patch.thinking {
            selection.baseline_effort = thinking;
        }
        if patch.baseline_tier.is_some() || matches!(patch.thinking, Some(Some(_))) {
            selection.tier_auto = false;
            selection.effort_auto = false;
        }
        if matches!(patch.explicit_model, Some(Some(_))) {
            selection.tier_auto = false;
        }
        let changed = selection != previous;
        Ok(Some((selection, changed)))
    }

    /// The model choice after the patch. Refuses one that the tier table and the providers cannot serve.
    fn plan_model(&self, session_id: &str, patch: &SessionPatch) -> Result<Option<ModelChange>> {
        if !patch.chooses_model() {
            return Ok(None);
        }
        let (stored_tier, workspace_id): (String, String) = self.store.read_with(|c| {
            Ok(c.query_row("SELECT baseline_tier, workspace_id FROM session WHERE id=?1", [session_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
        })?;
        let previous = self.session_selector(session_id, parse_tier(&stored_tier)?)?;
        let mut selector = previous.clone();
        if let Some(tier) = patch.baseline_tier {
            selector.tier = Some(tier);
        }
        if let Some(model) = &patch.explicit_model {
            selector.explicit_model = model.clone();
        }
        if let Some(thinking) = patch.thinking {
            selector.thinking = thinking;
        }
        let tier = selector.tier.ok_or_else(Error::internal)?;
        let mut router = TierRouter::new(self.load_tier_config(session_id, tier, Some(&workspace_id))?)
            .map_err(|_| Error::invalid())?;
        router.update_baseline(selector.clone()).map_err(|_| Error::invalid())?;
        let target = router.baseline().clone();
        if self.registry.provider_deleted(target.provider_id.as_str()) {
            return Err(Error::rpc(-32016, "PROVIDER_DELETED_RESELECT"));
        }
        let changed = selector != previous;
        Ok(Some(ModelChange { selector, target, changed }))
    }

    fn plan_features(&self, session_id: &str, patch: &SessionPatch) -> Result<Option<HarnessFeatures>> {
        let Some(wanted) = &patch.features_patch else { return Ok(None) };
        let mut features = self.load_features("session", session_id)?;
        let browser_before = features.enable_browser;
        features.apply_patch(wanted);
        browser::validate_feature_change(browser_before, &features)?;
        Ok(Some(features))
    }

    /// Brings the running session to what has been written.
    async fn apply_update(&self, session_id: &str, update: &Update, actor: Option<SessionActorHandle>) -> Result<()> {
        if update.patch.session_constraint.is_some() {
            // The kept request is no longer the prefix of the next one.
            self.registry.cache_keepalive.native.lock().expect("cache native").remove(session_id);
        }
        if let Some(features) = &update.features {
            self.apply_live_features(session_id, features.clone(), "session.update.features").await?;
        }
        if let (Some(model), Some(actor)) = (&update.model, actor) {
            if let Err(error) = actor.update_baseline(model.selector.clone()).await {
                return Err(self.drop_failed_actor(session_id, "session.update.apply", &error).await);
            }
            self.prewarm_agy(session_id, &model.target);
        }
        if let Some(policy) = &update.patch.policy_id {
            if let Some(state) = self.sessions.lock().expect("sessions").get(session_id) {
                *state.policy_id.lock().expect("policy") = policy.clone();
            }
        }
        Ok(())
    }

    /// Lets the AGY process that serves the session load the chosen model ahead of the next turn.
    fn prewarm_agy(&self, session_id: &str, target: &ResolvedModelTarget) {
        if target.provider_id.as_str() != "agy" {
            return;
        }
        let Some(agy) = self.registry.agy_bridge() else { return };
        let table = self.registry.capability_table();
        agy.prewarm_resident_model(session_id, &table.expand_model("agy", "agy", &target.model_id, target.thinking));
    }
}

impl Update {
    /// Writes the change, the event that tells the clients and the reply for a repeated request. Returns the reply and
    /// the sessions that were archived or restored.
    fn write(&self, tx: &Transaction<'_>, request: Request) -> std::result::Result<(Value, Vec<String>), StoreError> {
        if let Some(reply) = query_dedupe_in_tx(tx, &request.cmd)? {
            return Ok((reply, Vec::new()));
        }
        let (id, now) = (request.session_id.as_str(), request.now);
        let last_seq: i64 = tx
            .query_row(
                "SELECT stream.last_seq FROM stream JOIN session ON session.id=stream.id
                 WHERE session.id=?1 AND session.state<>'deleted'",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound { entity: "session", id: id.to_owned() })?;
        let actual_seq = last_seq as u64;
        if let Some(expected_seq) = request.expected_seq.filter(|seen| *seen != actual_seq) {
            return Err(StoreError::RevisionConflict { stream_id: id.to_owned(), expected_seq, actual_seq });
        }
        let needs_idle = self.patch.session_constraint.is_some() || self.patch.archived == Some(true);
        if needs_idle && has_active_run(tx, id)? {
            return Err(StoreError::SessionBusy { session_id: id.to_owned() });
        }

        self.write_settings(tx, id, now)?;
        let family = match self.patch.archived {
            Some(archived) => set_family_state(tx, id, if archived { "archived" } else { "idle" }, now)?,
            None => Vec::new(),
        };

        let mut patch = request.patch;
        let mut reason = "session.update";
        if let Some((selection, _)) = &self.selection {
            patch["auto_tier_selection"] = serde_json::to_value(selection)?;
        }
        if let Some(rule) = &self.patch.session_constraint {
            let rule = rule.clone().map(|text| {
                session_constraint::SessionConstraint::from_confirmation(text, &request.device, actual_seq + 1, now)
            });
            patch[session_constraint::KEY] = serde_json::to_value(rule)?;
            reason = session_constraint::REVISION_REASON;
        }
        let event = append_in_tx(
            tx,
            &NewEvent {
                event_id: &request.event_id,
                stream_id: id,
                kind: "session.changed",
                at_ms: now,
                operation_id: None,
                run_id: None,
                payload: &json!({"session_id": id, "patch": patch, "revision_reason": reason}),
            },
        )?;
        let reply = json!({
            "seq": event.seq.to_string(),
            "effective_at": "next_turn",
            "next_epoch_required": false,
        });
        insert_dedupe_in_tx(tx, &request.cmd, event.gseq, &reply.to_string())?;
        Ok((reply, family))
    }

    fn write_settings(&self, tx: &Transaction<'_>, id: &str, now: i64) -> std::result::Result<(), StoreError> {
        if let Some((selection, changed)) = &self.selection {
            meta::set(tx, &format!("auto_selection:{id}"), selection)?;
            if *changed || self.model.as_ref().is_some_and(|model| model.changed) {
                meta::set(tx, "auto_selection:last", selection)?;
            }
        }
        if let Some(ModelChange { selector, target, .. }) = &self.model {
            // The selector replaces its own four keys and leaves the others, such as the origin of an automation.
            tx.execute(
                "UPDATE session SET settings_json=json_patch(
                     json_remove(settings_json,'$.tier','$.explicit_model','$.thinking','$.duration'),?1),
                     model_id=?2, backend_id=?3, current_thinking=?4 WHERE id=?5",
                (
                    serde_json::to_string(selector)?,
                    &target.model_id,
                    target.provider_id.as_str(),
                    thinking_to_str(target.thinking),
                    id,
                ),
            )?;
        }
        if let Some(ultra) = self.patch.ultra {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json(?1)), updated_at_ms=?2 WHERE id=?3",
                (ultra.to_string(), now, id),
            )?;
        }
        if let Some(title) = &self.patch.title {
            tx.execute("UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3", (title, now, id))?;
        }
        if let Some(tier) = self.patch.baseline_tier {
            tx.execute(
                "UPDATE session SET baseline_tier=?1, active_tier=CASE WHEN state='idle' THEN ?1 ELSE active_tier END,
                     updated_at_ms=?2 WHERE id=?3",
                (tier_to_str(tier), now, id),
            )?;
        }
        if let Some(features) = &self.features {
            tx.execute(
                "UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3",
                (serde_json::to_string(features)?, now, id),
            )?;
        }
        if let Some(policy) = &self.patch.policy_id {
            tx.execute(
                "UPDATE session SET policy_json=?1, updated_at_ms=?2 WHERE id=?3",
                (json!({"policy_id": policy}).to_string(), now, id),
            )?;
        }
        Ok(())
    }
}

fn has_active_run(tx: &Transaction<'_>, session_id: &str) -> std::result::Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM run WHERE session_id=?1 AND state IN ('starting','running','gated','stopping'))",
        [session_id],
        |r| r.get(0),
    )?)
}

/// Archives or restores a session together with everything below it, and returns their ids.
fn set_family_state(
    tx: &Transaction<'_>,
    session_id: &str,
    state: &str,
    now: i64,
) -> std::result::Result<Vec<String>, StoreError> {
    let mut change = tx.prepare(
        "WITH RECURSIVE family(id) AS (
            VALUES (?3)
            UNION ALL
            SELECT s.id FROM session s JOIN family f ON s.parent_session_id=f.id
         )
         UPDATE session SET state=?1, updated_at_ms=?2
         WHERE id IN (SELECT id FROM family) AND state<>'deleted' RETURNING id",
    )?;
    let ids = change.query_map((state, now, session_id), |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Auto-approve skips every later prompt, so turning it on takes the same scope as an "always" answer.
pub(in crate::runtime_bridge) fn require_policy_scope(device: &Device, policy_id: Option<&str>) -> Result<()> {
    if policy_id == Some("auto_approve") {
        device.require(harness_types::DeviceScope::Manage)?;
    }
    Ok(())
}

/// A name without a meaning would look like a policy of its own to the clients, but act like "ask".
pub(in crate::runtime_bridge) fn known_policy(name: &str) -> Result<()> {
    permissions::ApprovalPolicy::named(name).map(|_| ()).ok_or_else(Error::invalid)
}

pub(in crate::runtime_bridge) fn parse_session_selector(value: &Value, tier: Tier) -> Result<ModelSelector> {
    let explicit_model = match value.get("explicit_model") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => return Err(Error::invalid()),
    };
    let thinking = match value.get("thinking") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(parse_thinking(s)?),
        _ => return Err(Error::invalid()),
    };
    Ok(ModelSelector { tier: Some(tier), explicit_model, thinking, duration: harness_types::OverrideDuration::Pinned })
}
