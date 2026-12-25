//! Turn queued notices into one accepted turn: its prompt, its card and the admission checks.

use super::*;
use harness_store::job_notifications::SUBAGENT_MESSAGE_KIND;

const MID_WORK_NOTICE_HINT: &str =
    "If this arrived while other work was in progress, take it into account and continue that work.\n";

fn borrow_route(route: &Option<JobRoute>) -> Option<(&str, &str, &str)> {
    route.as_ref().map(|(account, provider, model)| (account.as_str(), provider.as_str(), model.as_str()))
}

#[cfg(test)]
pub(in crate::runtime_bridge) fn accept_notification(
    store: &Store,
    dispatcher: &Dispatcher,
    row: &JobNotificationRecord,
) -> Result<Option<TurnRequest>> {
    accept_notifications(store, dispatcher, std::slice::from_ref(row), None)
}

/// A live Ultra lead has its own actor and no root wake worker. Turn its direct
/// member receipts into the same ordinary notification input, without rerouting it.
pub(in crate::runtime_bridge) fn accept_lead_notifications(
    store: &Store,
    dispatcher: &Dispatcher,
    registry: &ProviderRegistry,
    sid: &str,
    provider: &str,
    model: &str,
    rows: &[JobNotificationRecord],
) -> Result<Option<TurnRequest>> {
    let route = quota_automation::current_account(registry, provider, model)
        .map(|account| (account.to_string(), provider.to_owned(), model.to_owned()));
    if let Some((account, provider, model)) = &route {
        if quota_automation::hold_shared_job_wake(store, sid, account, provider, model)? {
            return Ok(None);
        }
    }
    accept_notifications(store, dispatcher, rows, route)
}

/// The notices of one turn, as the model and the user see them.
struct Notice {
    prompt: String,
    summary: String,
    /// The payload of the first notice. A batch lists all of them under `jobs`.
    payload: Value,
}

fn render(rows: &[JobNotificationRecord]) -> Result<Notice> {
    let row = &rows[0];
    let mut prompt = String::new();
    let mut summaries = Vec::new();
    let mut payloads = Vec::new();
    let mut changes = 0u64;
    for completion in rows {
        let payload: JobNotificationPayload = serde_json::from_str(&completion.payload)?;
        let raw: Value = serde_json::from_str(&completion.payload)?;
        changes = changes.saturating_add(raw["applied_file_changes"].as_u64().unwrap_or(0));
        let summary = payload
            .summary
            .clone()
            .unwrap_or_else(|| format!("Background job {} ended, status: {}.", payload.job_id, payload.status));
        push_completion(&mut prompt, &completion.kind, &payload, &summary, &raw);
        summaries.push(summary);
        payloads.push(raw);
    }
    // Such a notice may arrive at a tool boundary of unfinished work rather than after it.
    if delivers_at_tool_boundary(&row.kind) {
        prompt.push_str(MID_WORK_NOTICE_HINT);
    }
    if row.kind == AUTO_WAKE_KIND {
        prompt = AUTO_WAKE_PROMPT.to_owned();
    }
    let summary = summaries.join(" · ");
    let mut payload = payloads[0].clone();
    payload["applied_file_changes"] = json!(changes);
    if payloads.len() > 1 {
        payload["jobs"] = json!(payloads);
    }
    payload["id"] = json!(row.id);
    payload["kind"] = json!(row.kind);
    payload["created_at"] = json!(row.created_at);
    payload["summary"] = json!(summary);
    Ok(Notice { prompt, summary, payload })
}

fn push_completion(prompt: &mut String, kind: &str, payload: &JobNotificationPayload, summary: &str, raw: &Value) {
    prompt.push_str("<task-notification>\n");
    let mut field = |tag: &str, value: &str| {
        let value = value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        prompt.push_str(&format!("<{tag}>{value}</{tag}>\n"));
    };
    field("task-id", &payload.job_id);
    field("task-type", &payload.job_kind);
    field("status", &payload.status);
    if let Some(command) = &payload.command {
        field("command", command);
    }
    if let Some(code) = payload.exit_code {
        field("exit-code", &code.to_string());
    }
    if let Some(port) = payload.port {
        field("port", &port.to_string());
    }
    if let Some(error) = &payload.error {
        field("error", error);
    }
    field("summary", summary);
    if matches!(kind, "job.subagent" | SUBAGENT_MESSAGE_KIND) {
        if let Some(result) = raw["output"].as_str() {
            field("result", result);
        }
        if matches!(payload.status.as_str(), "waiting" | "reported") {
            field("reply-with", &subagent_background::how_to_reply(raw["name"].as_str().unwrap_or(&payload.job_id)));
        }
    }
    if kind == "job.bridge" && payload.output_refs.as_ref().is_some_and(|refs| !refs.is_empty()) {
        field("output-access", &format!("job(action: wait, job_id: {}) returns full output", payload.job_id));
    }
    prompt.push_str("</task-notification>\n");
}

/// Whether the notices may start their turn now.
#[derive(PartialEq)]
enum Check {
    Ready,
    /// Keep them for a later round.
    Wait,
    /// They can never start a turn any more.
    Obsolete,
}

/// A turn that waits for admission. One transaction checks it and stores its card.
struct Candidate {
    session_id: String,
    /// Of the first notice. It decides the checks and the route of the turn.
    kind: String,
    ids: Vec<String>,
    route: Option<JobRoute>,
    auto_handoff: Option<AutoHandoff>,
    notice: Notice,
    /// The first notice names the input and the message, so a retry after a restart finds the same card.
    lead_id: String,
    content_ref: harness_types::BlobRef,
}

type Checked<T> = std::result::Result<T, harness_store::StoreError>;

impl Candidate {
    fn input_id(&self) -> String {
        format!("jinp_{}", self.lead_id)
    }

    fn message_id(&self) -> MessageId {
        MessageId::new(format!("jmsg_{}", self.lead_id))
    }

    /// Store the card of a turn that may start, or settle notices that are obsolete.
    fn admit(&self, tx: &rusqlite::Transaction<'_>, now: i64) -> Checked<bool> {
        let check = self.check(tx, now)?;
        match check {
            Check::Ready => self.store_card(tx, now)?,
            Check::Wait => {}
            Check::Obsolete => {
                for id in &self.ids {
                    harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?;
                }
            }
        }
        Ok(check == Check::Ready)
    }

    fn check(&self, tx: &rusqlite::Transaction<'_>, now: i64) -> Checked<Check> {
        use harness_store::job_notifications::job_wake_allowed;
        let is_resume = self.kind == "quota.resume";
        if !job_wake_allowed(tx, &self.session_id, &self.ids, borrow_route(&self.route), is_resume, now)? {
            return Ok(Check::Wait);
        }
        if self.kind == "deploy.continue" {
            return self.check_deploy(tx);
        }
        if let Some(wake) = &self.auto_handoff {
            let params = wake.guard_params(&self.session_id, None);
            let valid = tx.query_row(AUTO_WAKE_VALID, params, |row| row.get::<_, bool>(0))?;
            return Ok(if valid { Check::Ready } else { Check::Obsolete });
        }
        if !self.kind.starts_with("quota.") {
            return Ok(Check::Ready);
        }
        if !quota_automation::enabled(tx)? {
            return Ok(Check::Wait);
        }
        let payload = &self.notice.payload;
        if !is_resume && payload["reset_at_ms"].as_i64().is_some_and(|reset| now >= reset) {
            return Ok(Check::Obsolete);
        }
        if is_resume
            && payload["persistent_handoff"].is_object()
            && !quota_automation::persistent::admit(tx, &self.session_id, payload)?
        {
            return Ok(Check::Wait);
        }
        Ok(Check::Ready)
    }

    /// A deploy continuation follows the run it continues, and only while nothing else happened in the session.
    fn check_deploy(&self, tx: &rusqlite::Transaction<'_>) -> Checked<Check> {
        let source = self.notice.payload["source_run"].as_str().unwrap_or_default();
        let terminal: Option<(i64, String)> = tx
            .query_row(
                "SELECT seq,COALESCE(json_extract(payload_json,'$.reason'),'') FROM event
                 WHERE stream_id=?1 AND run_id=?2 AND type='run.finished' ORDER BY seq DESC LIMIT 1",
                (&self.session_id, source),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((seq, reason)) = terminal else { return Ok(Check::Wait) };
        let fresh: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1
                AND state='idle' AND parent_session_id IS NULL AND backend_id='chatgpt' AND model_id=?3
                AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND
                    (type IN ('run.started','input.uncertain') OR (type='input.enqueued' AND
                    COALESCE(json_extract(payload_json,'$.role'),'user')<>'system_notification'))))",
            (&self.session_id, seq, harness_providers::chatgpt::persistent::MODEL),
            |r| r.get(0),
        )?;
        // A parked run whose terminal landed as batch_boundary (the new actor was busy, so the finish
        // was not committed as hot_deploy_continued) still owes its continuation turn.
        let owed = matches!(reason.as_str(), "hot_deploy_continued" | "batch_boundary");
        Ok(if owed && fresh { Check::Ready } else { Check::Obsolete })
    }

    fn store_card(&self, tx: &rusqlite::Transaction<'_>, now: i64) -> Checked<()> {
        let event_id = format!("evt_jnotif_{}", self.lead_id);
        // A restart after the card was written reuses the same input and message IDs.
        if event_exists(tx, &event_id)? {
            return Ok(());
        }
        let steer = notification_policy(&self.kind) == Some(harness_runtime::InputPolicy::Steer);
        let payload = json!({
            "input_id": self.input_id(),
            "message_id": self.message_id(),
            "role": "system_notification",
            "display_text": self.notice.summary,
            "content_ref": self.content_ref,
            "model_content_ref": self.content_ref,
            "requested_delivery": if steer { "steer" } else { "queue" },
            "notification": self.notice.payload,
        });
        let card = NewEvent {
            event_id: &event_id,
            stream_id: &self.session_id,
            kind: "input.enqueued",
            at_ms: now,
            operation_id: None,
            run_id: None,
            payload: &payload,
        };
        let seq = append_in_tx(tx, &card)?.seq as i64;
        tx.execute(
            "INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,is_pinned,complete,source_event_id)
             VALUES (?1,?2,'user',?3,?4,?5,0,1,?6)",
            (
                self.message_id().as_str(),
                &self.session_id,
                seq,
                &self.content_ref.blake3,
                self.notice.summary.chars().take(160).collect::<String>(),
                &event_id,
            ),
        )?;
        Ok(())
    }

    /// The model of a turn that must not run on the one the session has selected.
    fn selector(&self, store: &Store) -> Result<Option<ModelSelector>> {
        use harness_providers::chatgpt::persistent::MODEL;
        let turn_only = |model: String, thinking| ModelSelector {
            tier: None,
            explicit_model: Some(model),
            thinking,
            duration: OverrideDuration::Turn,
        };
        let persistent = || turn_only(format!("chatgpt/{MODEL}"), Some(ThinkingLevel::Persistent));
        if let Some(wake) = &self.auto_handoff {
            return Ok(Some(turn_only(format!("{}/{}", wake.provider_id, wake.model_id), None)));
        }
        let payload = &self.notice.payload;
        match self.kind.as_str() {
            "deploy.continue" => return Ok(Some(persistent())),
            "quota.resume" => return Ok(payload["persistent_handoff"].is_object().then(persistent)),
            kind if kind.starts_with("quota.") => {}
            _ => return Ok(None),
        }
        let (Some(provider), Some(model)) = (payload["provider_id"].as_str(), payload["model_id"].as_str()) else {
            return Ok(None);
        };
        let native = provider == "chatgpt"
            && model == MODEL
            && store.read_with(|db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session
                     WHERE id=?1 AND backend_id=?2 AND model_id=?3 AND current_thinking='persistent')",
                    (&self.session_id, provider, model),
                    |r| r.get::<_, bool>(0),
                )?)
            })?;
        Ok(Some(turn_only(format!("{provider}/{model}"), native.then_some(ThinkingLevel::Persistent))))
    }
}

/// Store the card of the turn that delivers `rows`, or None when they may not start one now.
pub(super) fn accept_notifications(
    store: &Store,
    dispatcher: &Dispatcher,
    rows: &[JobNotificationRecord],
    route: Option<JobRoute>,
) -> Result<Option<TurnRequest>> {
    let row = &rows[0];
    let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
    if route.is_some()
        && !store.read_with(|c| {
            harness_store::job_notifications::job_wake_allowed(
                c,
                &row.session_id,
                &ids,
                borrow_route(&route),
                row.kind == "quota.resume",
                auth::now_ms(),
            )
        })?
    {
        return Ok(None);
    }
    let notice = render(rows)?;
    let auto_handoff = (row.kind == AUTO_WAKE_KIND).then(|| serde_json::from_str(&row.payload)).transpose()?;
    let blocks = vec![Block::Text { text: notice.prompt.clone() }];
    let candidate = Candidate {
        session_id: row.session_id.clone(),
        kind: row.kind.clone(),
        ids,
        route,
        auto_handoff,
        notice,
        lead_id: row.id.clone(),
        content_ref: store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?,
    };
    let now = auth::now_ms();
    let (accepted, candidate) = dispatcher.commit(move |s| {
        let accepted = s.write_with(move |tx, _| Ok((candidate.admit(tx, now)?, candidate)))?;
        Ok(accepted)
    })?;
    if !accepted {
        return Ok(None);
    }
    let selector = candidate.selector(store)?;
    let (input_id, message_id) = (candidate.input_id(), candidate.message_id());
    let mut request = TurnRequest::new(candidate.notice.prompt).with_input_id(input_id).with_content(blocks);
    request.override_selector = selector;
    request.accepted_message_id = Some(message_id);
    request.job_notification_meta = Some(candidate.notice.payload);
    request.job_notification_ids = candidate.ids;
    request.job_notification_route = candidate.route;
    Ok(Some(request))
}
