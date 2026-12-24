//! Turn queued notices into one accepted turn: its prompt, its card and the admission checks.

use super::*;

const MID_WORK_NOTICE_HINT: &str =
    "If this arrived while other work was in progress, take it into account and continue that work.\n";

fn borrow_route(route: &Option<(String, String, String)>) -> Option<(&str, &str, &str)> {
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
        .map(|account| (account, provider.to_owned(), model.to_owned()));
    if let Some((account, provider, model)) = &route {
        if quota_automation::hold_shared_job_wake(store, sid, account, provider, model)? {
            return Ok(None);
        }
    }
    accept_notifications(store, dispatcher, rows, route)
}

pub(super) fn accept_notifications(
    store: &Store,
    dispatcher: &Dispatcher,
    rows: &[JobNotificationRecord],
    route: Option<(String, String, String)>,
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
    let mut prompt = String::new();
    let mut notifications = Vec::new();
    let mut summaries = Vec::new();
    let mut changes = 0u64;
    for completion in rows {
        let payload: JobNotificationPayload = serde_json::from_str(&completion.payload)?;
        let raw: Value = serde_json::from_str(&completion.payload)?;
        changes = changes.saturating_add(raw["applied_file_changes"].as_u64().unwrap_or(0));
        let summary = payload
            .summary
            .clone()
            .unwrap_or_else(|| format!("后台作业 {} 已结束，状态：{}。", payload.job_id, payload.status));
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
        field("summary", &summary);
        if completion.kind == "job.subagent" {
            if let Some(result) = raw["output"].as_str() {
                field("result", result);
            }
        }
        if completion.kind == "job.bridge" && payload.output_refs.as_ref().is_some_and(|refs| !refs.is_empty()) {
            field("output-access", &format!("job(action: wait, job_id: {}) returns full output", payload.job_id));
        }
        prompt.push_str("</task-notification>\n");
        summaries.push(summary);
        notifications.push(raw);
    }
    // Such a notice may arrive at a tool boundary of unfinished work rather than after it.
    if delivers_at_tool_boundary(&row.kind) {
        prompt.push_str(MID_WORK_NOTICE_HINT);
    }
    let auto_handoff =
        (row.kind == AUTO_WAKE_KIND).then(|| serde_json::from_str::<AutoHandoff>(&row.payload)).transpose()?;
    if auto_handoff.is_some() {
        prompt = AUTO_WAKE_PROMPT.to_owned();
    }
    let summary = summaries.join(" · ");
    let blocks = vec![Block::Text { text: prompt.clone() }];
    let content_ref = store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
    let input_id = format!("jinp_{}", row.id);
    let message_id = MessageId::new(format!("jmsg_{}", row.id));
    let event_id = format!("evt_jnotif_{}", row.id);
    let mut notification = notifications[0].clone();
    notification["applied_file_changes"] = json!(changes);
    if notifications.len() > 1 {
        notification["jobs"] = json!(notifications);
    }
    notification["id"] = json!(row.id);
    notification["kind"] = json!(row.kind);
    notification["created_at"] = json!(row.created_at);
    notification["summary"] = json!(summary);
    let event = json!({
        "input_id": input_id,
        "message_id": message_id,
        "role": "system_notification",
        "display_text": summary,
        "content_ref": content_ref,
        "model_content_ref": content_ref,
        "requested_delivery": if notification_policy(&row.kind) == Some(harness_runtime::InputPolicy::Steer) { "steer" } else { "queue" },
        "notification": notification,
    });
    let sid = row.session_id.clone();
    let receipt_ids = ids.clone();
    let message_id_tx = message_id.clone();
    let now = auth::now_ms();
    let quota = row.kind.starts_with("quota.");
    let is_resume = row.kind == "quota.resume";
    let expires = (quota && !is_resume).then(|| notification["reset_at_ms"].as_i64()).flatten();
    let admission_route = route.clone();
    let auto_check = auto_handoff.clone();
    let deploy_resume =
        (row.kind == "deploy.continue").then(|| notification["source_run"].as_str().unwrap_or_default().to_owned());
    let deploy_resume_check = deploy_resume.clone();
    let handoff = (is_resume && notification["persistent_handoff"].is_object()).then(|| notification.clone());
    let accepted = dispatcher.commit(move |s| s.write_with(move |tx, _| {
        if !harness_store::job_notifications::job_wake_allowed(tx, &sid, &ids, borrow_route(&admission_route), is_resume, now)? {
            return Ok(false);
        }
        if let Some(source) = &deploy_resume_check {
            let terminal: Option<(i64, String)> = tx.query_row(
                "SELECT seq,COALESCE(json_extract(payload_json,'$.reason'),'') FROM event
                 WHERE stream_id=?1 AND run_id=?2 AND type='run.finished' ORDER BY seq DESC LIMIT 1",
                (&sid, source), |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?;
            let Some((seq, reason)) = terminal else { return Ok(false); };
            let fresh: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1
                AND state='idle' AND parent_session_id IS NULL AND backend_id='chatgpt' AND model_id=?3
                AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND
                    (type IN ('run.started','input.uncertain') OR (type='input.enqueued' AND
                    COALESCE(json_extract(payload_json,'$.role'),'user')<>'system_notification'))))
                ", (&sid,seq,harness_providers::chatgpt::persistent::MODEL), |r| r.get(0))?;
            // A parked run whose terminal landed as batch_boundary (the new actor was busy, so the finish
            // was not committed as hot_deploy_continued) still owes its continuation turn.
            if !matches!(reason.as_str(), "hot_deploy_continued" | "batch_boundary") || !fresh {
                for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
                return Ok(false);
            }
        }
        if let Some(wake) = &auto_check {
            if !tx.query_row(AUTO_WAKE_VALID, wake.guard_params(&sid, None), |row| row.get::<_,bool>(0))? {
                for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
                return Ok(false);
            }
        }
        if quota && !tx.query_row(quota_automation::ENABLED, [], |r| r.get::<_,bool>(0))? { return Ok(false); }
        if expires.is_some_and(|reset| now >= reset) {
            for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
            return Ok(false);
        }
        if let Some(payload) = &handoff {
            if !quota_automation::persistent::admit(tx, &sid, payload)? { return Ok(false); }
        }
        // A restart after the card was written reuses the same input and message IDs.
        if !event_exists(tx, &event_id)? {
            let card = NewEvent {
                event_id: &event_id, stream_id: &sid, kind: "input.enqueued", at_ms: now,
                operation_id: None, run_id: None, payload: &event,
            };
            let seq = append_in_tx(tx, &card)?.seq as i64;
            tx.execute(
                "INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,is_pinned,complete,source_event_id)
                 VALUES (?1,?2,'user',?3,?4,?5,0,1,?6)",
                (message_id_tx.as_str(), &sid, seq, &content_ref.blake3,
                 summary.chars().take(160).collect::<String>(), &event_id),
            )?;
        }
        Ok(true)
    }).map_err(Error::from))?;
    if !accepted {
        return Ok(None);
    }
    let mut request = TurnRequest::new(prompt).with_input_id(input_id).with_content(blocks);
    if deploy_resume.is_some() || (is_resume && notification["persistent_handoff"].is_object()) {
        request.override_selector = Some(ModelSelector {
            tier: None,
            explicit_model: Some(format!("chatgpt/{}", harness_providers::chatgpt::persistent::MODEL)),
            thinking: Some(ThinkingLevel::Persistent),
            duration: OverrideDuration::Turn,
        });
    }
    if quota && !is_resume {
        if let (Some(provider), Some(model)) = (notification["provider_id"].as_str(), notification["model_id"].as_str())
        {
            let native = provider == "chatgpt"
                && model == harness_providers::chatgpt::persistent::MODEL
                && store.read_with(|db| {
                    Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM session
                    WHERE id=?1 AND backend_id=?2 AND model_id=?3 AND current_thinking='persistent')",
                        (&row.session_id, provider, model),
                        |r| r.get::<_, bool>(0),
                    )?)
                })?;
            request.override_selector = Some(ModelSelector {
                tier: None,
                explicit_model: Some(format!("{provider}/{model}")),
                thinking: native.then_some(ThinkingLevel::Persistent),
                duration: OverrideDuration::Turn,
            });
        }
    }
    if let Some(wake) = auto_handoff {
        request.override_selector = Some(ModelSelector {
            tier: None,
            explicit_model: Some(format!("{}/{}", wake.provider_id, wake.model_id)),
            thinking: None,
            duration: OverrideDuration::Turn,
        });
    }
    request.accepted_message_id = Some(message_id);
    request.job_notification_meta = Some(notification);
    request.job_notification_ids = receipt_ids;
    request.job_notification_route = route;
    Ok(Some(request))
}
