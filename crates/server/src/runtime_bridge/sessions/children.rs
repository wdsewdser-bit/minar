//! The rows of child sessions: a new child, and a child that goes on.

use super::*;

pub(in crate::runtime_bridge) fn is_child_session(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND parent_session_id IS NOT NULL)",
            [sid],
            |row| row.get(0),
        )?)
    })?)
}

pub(in crate::runtime_bridge) fn is_api_child(store: &Store, sid: &str) -> Result<bool> {
    is_child_session(store, sid)
}

pub(in crate::runtime_bridge) struct ChildSessionMeta<'a> {
    pub name_base: &'a str,
    pub task_summary: &'a str,
    pub call_id: &'a str,
    pub trigger: &'a str,
    pub trigger_reason: Option<&'a str>,
    pub brief: &'a str,
    pub readonly: bool,
    pub automatic: bool,
}

fn insert_child_session(
    dispatcher: &Dispatcher,
    parent: &str,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    meta: ChildSessionMeta<'_>,
    api_child: Option<subagent::api::ChildSettings>,
    background: Option<subagent_background::Job>,
    team_kind: Option<harness_store::team::TeamKind>,
) -> Result<(Option<u64>, String)> {
    let name_base = meta.name_base.to_owned();
    let brief_excerpt: String = meta.brief.chars().take(2000).collect();
    let mut settings_obj = json!({
        "tier": tier,
        "thinking": thinking,
        "explicit_model": format!("{provider}/{model}"),
        "child_mode": if api_child.is_some() { "api" } else { "bridge" },
        "call_id": meta.call_id,
        "trigger": meta.trigger,
        "trigger_reason": meta.trigger_reason,
        "brief": brief_excerpt,
        "task_summary": meta.task_summary,
        "readonly": meta.readonly,
        "automatic": meta.automatic,
    });
    if let Some(child) = api_child {
        settings_obj["api_child"] = json!(child);
    }
    let features = serde_json::to_string(features)?;
    let (parent, sid, provider, model) = (parent.to_owned(), sid.to_owned(), provider.to_owned(), model.to_owned());
    let created = json!({ "session_id": sid, "parent_session_id": parent, "title": "子代理",
        "baseline_tier": tier, "active_tier": tier, "backend": provider, "model": model, "thinking": thinking })
    .to_string();
    let now = auth::now_ms();
    let event = format!("evt_{}", auth::random_secret()?);
    dispatcher.commit(move |store| store.write_with(move |tx, _| {
        // Allocate within the admission transaction so parallel dispatches cannot claim the same name.
        let name = {
            let mut query = tx.prepare("SELECT EXISTS(SELECT 1 FROM session WHERE parent_session_id=?1
                AND json_extract(settings_json,'$.subagent_name')=?2 COLLATE NOCASE)")?;
            let mut name = name_base.clone();
            let mut suffix = 2;
            while query.query_row((&parent, &name), |row| row.get::<_, bool>(0))? {
                name = format!("{name_base}-{suffix}");
                suffix += 1;
            }
            name
        };
        settings_obj["subagent_name"] = json!(name);
        let settings = settings_obj.to_string();
        tx.execute("INSERT INTO stream (id,kind,last_seq) VALUES (?1,'session',1)", [&sid])?;
        let inserted = tx.execute("INSERT INTO session (id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                features_json,policy_json,settings_json,current_thinking, state,created_at_ms,updated_at_ms,parent_session_id)
            SELECT ?1,workspace_id,'子代理',?2,?2,?3,?4,?5,policy_json,?6,?7,'idle',?8,?8,id
            FROM session WHERE id=?9 AND state<>'deleted' AND (parent_session_id IS NULL OR
                (?10 AND EXISTS(SELECT 1 FROM team_cards WHERE child=?9 AND kind='lead' AND state='running')))",
            (&sid,tier_to_str(tier),&provider,&model,&features,&settings,thinking_to_str(thinking),now,&parent,
             matches!(team_kind,Some(harness_store::team::TeamKind::OneShot | harness_store::team::TeamKind::Resident))))?;
        if inserted == 0 { return Err(harness_store::StoreError::NotFound { entity: "parent session", id: parent }); }
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES (?1,?2,1,'session.created',1,?3,?4)", (&event,&sid,now,&created))?;
        Ok((background.as_ref().map(|job| job.insert_with_kind(tx, now, team_kind.unwrap_or_default())).transpose()?, name))
    }).map_err(Error::from))
}

pub(in crate::runtime_bridge) fn insert_api_child_session(
    dispatcher: &Dispatcher,
    parent: &str,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    child: subagent::api::ChildSettings,
    meta: ChildSessionMeta<'_>,
    background: Option<subagent_background::Job>,
    team_kind: Option<harness_store::team::TeamKind>,
) -> Result<(Option<u64>, String)> {
    insert_child_session(
        dispatcher,
        parent,
        sid,
        provider,
        model,
        tier,
        thinking,
        features,
        meta,
        Some(child),
        background,
        team_kind,
    )
}

pub(in crate::runtime_bridge) fn insert_bridge_child_session(
    dispatcher: &Dispatcher,
    parent: &str,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    meta: ChildSessionMeta<'_>,
    background: Option<subagent_background::Job>,
) -> Result<(Option<u64>, String)> {
    insert_child_session(
        dispatcher, parent, sid, provider, model, tier, thinking, features, meta, None, background, None,
    )
}

pub(in crate::runtime_bridge) struct ResumableChild {
    pub child_id: String,
    pub parent_session_id: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    pub readonly: bool,
    pub trigger_reason: Option<String>,
    pub legacy_events: Vec<(String, String, i64)>,
}

pub(in crate::runtime_bridge) fn lookup_resumable_child(
    store: &Store,
    parent_session_id: &str,
    resume_id: &str,
) -> std::result::Result<ResumableChild, String> {
    let selector = resume_id.to_owned();
    let pid = parent_session_id.to_owned();
    store
        .read_with(move |c| {
            let sid = c.query_row(
                "SELECT COALESCE(
                    (SELECT id FROM session WHERE id=?1),
                    (SELECT id FROM session WHERE parent_session_id=?2 AND state<>'deleted'
                     AND COALESCE(json_extract(settings_json,'$.subagent_name'), '旧子代理#' || substr(id,-12))=?1 COLLATE NOCASE
                     ORDER BY created_at_ms, rowid LIMIT 1),
                    (SELECT json_extract(payload_json,'$.child_id') FROM event
                     WHERE stream_id=?2 AND type='subagent.started' AND ?1='旧子代理#' || substr(json_extract(payload_json,'$.child_id'),-12)
                     ORDER BY seq LIMIT 1), ?1)",
                (&selector, &pid), |r| r.get::<_, String>(0),
            )?;
            let mut q = c.prepare(
                "WITH previous AS (SELECT j.spec_json AS route FROM job j
                     WHERE j.session_id=?2 AND j.kind='subagent' AND json_extract(j.spec_json,'$.child_id')=?1
                       AND EXISTS (SELECT 1 FROM team_card WHERE child=?1) ORDER BY j.rowid DESC LIMIT 1)
                 SELECT parent_session_id,COALESCE(json_extract(route,'$.tier'),json_extract(settings_json,'$.tier'),active_tier),
                     COALESCE(json_extract(route,'$.provider_id'),backend_id),COALESCE(json_extract(route,'$.model_id'),model_id),
                     COALESCE(json_extract(route,'$.thinking'),current_thinking),settings_json
                 FROM session LEFT JOIN previous ON TRUE WHERE id=?1 AND state<>'deleted'",
            )?;
            let mut rows = q.query((&sid,&pid))?;
            let row = if let Some(r) = rows.next()? {
                Some((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            } else {
                None
            };
            if let Some((row_parent, tier_s, backend_id, model_id, thinking_s, settings_raw)) = row {
                if row_parent.as_deref() != Some(pid.as_str()) {
                    return Ok(Err(format!(
                        "CROSS_PARENT_SUBAGENT_RESUME: subagent '{sid}' does not belong to parent session '{pid}'"
                    )));
                }
                let settings: Value = serde_json::from_str(&settings_raw).unwrap_or_else(|_| json!({}));
                let tier: Tier = serde_json::from_value(json!(tier_s)).unwrap_or(Tier::Med);
                let thinking: ThinkingLevel =
                    serde_json::from_value(json!(thinking_s)).unwrap_or(ThinkingLevel::Medium);
                let readonly = settings
                    .get("readonly")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let trigger_reason = settings
                    .get("trigger_reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return Ok(Ok(ResumableChild {
                    child_id: sid,
                    parent_session_id: row_parent,
                    provider_id: backend_id,
                    model_id,
                    tier,
                    thinking,
                    readonly,
                    trigger_reason,
                    legacy_events: Vec::new(),
                }));
            }

            // Legacy pre-upgrade subagents without a child session row still recorded child_id on parent events.
            let mut q = c.prepare(
                "SELECT stream_id, type, payload_json, at_ms
                 FROM event
                 WHERE (type IN ('subagent.started','subagent.completed','subagent.failed')
                        OR (type = 'tool.state' AND json_extract(payload_json,'$.name') = 'subagent'))
                   AND json_extract(payload_json,'$.child_id') = ?1
                 ORDER BY seq ASC",
            )?;
            let mut rows = q.query([&sid])?;
            let mut legacy_events = Vec::new();
            while let Some(r) = rows.next()? {
                let stream_id: String = r.get(0)?;
                let etype: String = r.get(1)?;
                let payload_json: String = r.get(2)?;
                let at_ms: i64 = r.get(3)?;
                if stream_id != pid {
                    return Ok(Err(format!(
                        "CROSS_PARENT_SUBAGENT_RESUME: subagent '{sid}' belongs to another parent session"
                    )));
                }
                legacy_events.push((etype, payload_json, at_ms));
            }
            if legacy_events.is_empty() {
                return Ok(Err(format!(
                    "UNKNOWN_SUBAGENT_ID: subagent '{sid}' was not found"
                )));
            }
            let (p_tier, p_backend, p_model, p_thinking) = match c.query_row(
                "SELECT active_tier, backend_id, model_id, current_thinking FROM session WHERE id=?1 AND state<>'deleted'",
                [&pid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            ) {
                Ok(p) => p,
                Err(_) => (
                    "med".to_owned(),
                    String::new(),
                    String::new(),
                    "medium".to_owned(),
                ),
            };
            let mut tier: Tier = serde_json::from_value(json!(p_tier)).unwrap_or(Tier::Med);
            let mut thinking: ThinkingLevel =
                serde_json::from_value(json!(p_thinking)).unwrap_or(ThinkingLevel::Medium);
            let mut provider_id = p_backend;
            let mut model_id = p_model;
            let mut readonly = true;
            let mut trigger_reason = None;
            for (_, raw, _) in &legacy_events {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    if let Ok(t) = serde_json::from_value::<Tier>(v["tier"].clone()) {
                        tier = t;
                    }
                    if let Ok(th) = serde_json::from_value::<ThinkingLevel>(v["thinking"].clone()) {
                        thinking = th;
                    }
                    if let Some(p) = v["provider"].as_str().filter(|s| !s.is_empty()) {
                        provider_id = p.to_owned();
                    }
                    if let Some(m) = v["model"].as_str().filter(|s| !s.is_empty()) {
                        model_id = m.to_owned();
                    }
                    if let Some(ro) = v["readonly"].as_bool() {
                        readonly = ro;
                    }
                    if let Some(tr) = v["trigger_reason"].as_str().filter(|s| !s.is_empty()) {
                        trigger_reason = Some(tr.to_owned());
                    }
                }
            }
            Ok(Ok(ResumableChild {
                child_id: sid,
                parent_session_id: None,
                provider_id,
                model_id,
                tier,
                thinking,
                readonly,
                trigger_reason,
                legacy_events,
            }))
        })
        .map_err(|e| e.to_string())?
}

pub(in crate::runtime_bridge) fn next_run_seq_for_stream(store: &Store, sid: &str) -> u64 {
    let sid = sid.to_owned();
    let prefix = format!("{sid}-run-");
    store
        .read_with(move |c| {
            let mut q = c.prepare("SELECT DISTINCT run_id FROM event WHERE stream_id = ?1 AND run_id IS NOT NULL")?;
            let mut rows = q.query([&sid])?;
            let mut max_n: u64 = 0;
            while let Some(r) = rows.next()? {
                let rid: String = r.get(0)?;
                if let Some(rest) = rid.strip_prefix(&prefix) {
                    if let Ok(n) = rest.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                } else {
                    max_n = max_n.max(1);
                }
            }
            Ok(max_n)
        })
        .unwrap_or(0)
        + 1
}

pub(in crate::runtime_bridge) fn touch_resumed_child_session(
    dispatcher: &Dispatcher,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    readonly: bool,
    api_child: Option<subagent::api::ChildSettings>,
    brief: &str,
    task_summary: &str,
    background: Option<subagent_background::Job>,
) -> Result<(Option<u64>, String)> {
    let task_summary = task_summary.to_owned();
    let (sid, provider, model) = (sid.to_owned(), provider.to_owned(), model.to_owned());
    let features_json = serde_json::to_string(features)?;
    let brief_excerpt: String = brief.chars().take(2000).collect();
    let now = auth::now_ms();
    dispatcher.commit(move |store| {
        store
            .write_with(move |tx, _| {
                let raw: String = tx.query_row(
                    "SELECT settings_json FROM session WHERE id=?1 AND state<>'deleted'",
                    [&sid],
                    |r| r.get(0),
                )?;
                let mut settings: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                settings["tier"] = json!(tier);
                settings["thinking"] = json!(thinking);
                settings["explicit_model"] = json!(format!("{provider}/{model}"));
                settings["readonly"] = json!(readonly);
                settings["brief"] = json!(brief_excerpt);
                let name = settings["subagent_name"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| legacy_child_name(&sid));
                settings["subagent_name"] = json!(name);
                settings["task_summary"] = json!(task_summary);
                settings["child_mode"] = json!(if api_child.is_some() { "api" } else { "bridge" });
                if let Some(child) = api_child {
                    settings["api_child"] = json!(child);
                } else if let Some(obj) = settings.as_object_mut() {
                    obj.remove("api_child");
                }
                let settings_str = settings.to_string();
                tx.execute(
                    "UPDATE session SET active_tier=?2, backend_id=?3, model_id=?4, current_thinking=?5, features_json=?6, settings_json=?7, updated_at_ms=?8 WHERE id=?1",
                    (
                        &sid,
                        tier_to_str(tier),
                        &provider,
                        &model,
                        thinking_to_str(thinking),
                        &features_json,
                        &settings_str,
                        now,
                    ),
                )?;
                // Foreground resumes do not create jobs. Settle outstanding attempts for
                // either kind of resume atomically with admission, not on a later drain.
                tx.execute("UPDATE job_notification SET delivered_at=?2,
                    payload=json_set(payload,'$.superseded',json('true'))
                    WHERE session_id=(SELECT parent_session_id FROM session WHERE id=?1)
                    AND kind='job.subagent' AND delivered_at IS NULL AND json_extract(payload,'$.child_id')=?1", (&sid, now))?;
                Ok((background.as_ref().map(|job| job.insert(tx, now)).transpose()?, name))
            })
            .map_err(Error::from)
    })
}
