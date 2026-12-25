//! The rows of child sessions: a new child, a child that goes on, and the child that a resume means.

use super::*;
use harness_store::{
    event_log::{append_in_tx, NewEvent},
    team::TeamKind,
    StoreError,
};
use rusqlite::{Connection, OptionalExtension, Transaction};

type Stored<T> = std::result::Result<T, StoreError>;
type Settings = serde_json::Map<String, Value>;

pub(in crate::runtime_bridge) fn is_child_session(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND parent_session_id IS NOT NULL)",
            [sid],
            |row| row.get(0),
        )?)
    })?)
}

/// How a new child was dispatched.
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

/// Where a child runs. Its first run and every later one set this anew.
pub(in crate::runtime_bridge) struct ChildRun<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    pub features: &'a HarnessFeatures,
    /// The settings of a child with an actor of its own. The AGY command line has none.
    pub api: Option<subagent::api::ChildSettings>,
    /// The job of a child in the background.
    pub job: Option<subagent_background::Job>,
}

impl ChildRun<'_> {
    /// The part of the session settings that a run sets.
    fn settings(&self, readonly: bool, brief: &str, task_summary: &str) -> Settings {
        let settings = [
            ("tier", json!(self.tier)),
            ("thinking", json!(self.thinking)),
            ("explicit_model", json!(format!("{}/{}", self.provider, self.model))),
            ("child_mode", json!(if self.api.is_some() { "api" } else { "bridge" })),
            ("readonly", json!(readonly)),
            ("brief", json!(brief.chars().take(2000).collect::<String>())),
            ("task_summary", json!(task_summary)),
        ];
        let api = self.api.as_ref().map(|api| ("api_child", json!(api)));
        settings.into_iter().chain(api).map(|(key, value)| (key.to_owned(), value)).collect()
    }
}

/// Stores the session of a new child. Returns the dispatch number of its job and the name it got.
pub(in crate::runtime_bridge) fn insert_child_session(
    dispatcher: &Dispatcher,
    parent: &str,
    sid: &str,
    run: ChildRun<'_>,
    meta: ChildSessionMeta<'_>,
    team: Option<TeamKind>,
) -> Result<(Option<u64>, String)> {
    let mut settings = run.settings(meta.readonly, meta.brief, meta.task_summary);
    settings.insert("call_id".into(), json!(meta.call_id));
    settings.insert("trigger".into(), json!(meta.trigger));
    settings.insert("trigger_reason".into(), json!(meta.trigger_reason));
    settings.insert("automatic".into(), json!(meta.automatic));
    let created = json!({
        "session_id": sid,
        "parent_session_id": parent,
        "title": "子代理",
        "baseline_tier": run.tier,
        "active_tier": run.tier,
        "backend": run.provider,
        "model": run.model,
        "thinking": run.thinking,
    });
    let features = serde_json::to_string(run.features)?;
    let (tier, thinking) = (tier_to_str(run.tier), thinking_to_str(run.thinking));
    let (provider, model, name_base) = (run.provider.to_owned(), run.model.to_owned(), meta.name_base.to_owned());
    let (parent, sid, job) = (parent.to_owned(), sid.to_owned(), run.job);
    let (now, event_id) = (auth::now_ms(), format!("evt_{}", auth::random_secret()?));
    // Only a lead at work may have children below it, and only members of its team.
    let member = matches!(team, Some(TeamKind::OneShot | TeamKind::Resident));
    let write = move |tx: &Transaction<'_>| {
        // Named inside the transaction, so that two dispatches at once cannot get the same name.
        let name = free_child_name(tx, &parent, &name_base)?;
        settings.insert("subagent_name".into(), json!(name));
        let settings = Value::Object(settings).to_string();
        tx.execute("INSERT INTO stream (id,kind,last_seq) VALUES (?1,'session',0)", [&sid])?;
        let inserted = tx.execute(
            "INSERT INTO session (id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                features_json,policy_json,settings_json,current_thinking,state,created_at_ms,updated_at_ms,parent_session_id)
             SELECT ?1,workspace_id,'子代理',?2,?2,?3,?4,?5,policy_json,?6,?7,'idle',?8,?8,id
             FROM session WHERE id=?9 AND state<>'deleted' AND (parent_session_id IS NULL OR
                (?10 AND EXISTS(SELECT 1 FROM team_cards WHERE child=?9 AND kind='lead' AND state='running')))",
            (&sid, tier, &provider, &model, &features, &settings, thinking, now, &parent, member),
        )?;
        if inserted == 0 {
            return Err(StoreError::NotFound { entity: "parent session", id: parent });
        }
        let event = NewEvent {
            event_id: &event_id,
            stream_id: &sid,
            kind: "session.created",
            at_ms: now,
            operation_id: None,
            run_id: None,
            payload: &created,
        };
        append_in_tx(tx, &event)?;
        let seq = job.map(|job| job.insert_with_kind(tx, now, team.unwrap_or_default())).transpose()?;
        Ok((seq, name))
    };
    dispatcher.commit(move |store| store.write_with(move |tx, _| write(tx)).map_err(Error::from))
}

/// The wished name, with a number if another child of this parent has it.
fn free_child_name(tx: &Transaction<'_>, parent: &str, wished: &str) -> Stored<String> {
    let mut taken = tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM session WHERE parent_session_id=?1
         AND json_extract(settings_json,'$.subagent_name')=?2 COLLATE NOCASE)",
    )?;
    let mut name = wished.to_owned();
    let mut number = 2;
    while taken.query_row((parent, &name), |row| row.get::<_, bool>(0))? {
        name = format!("{wished}-{number}");
        number += 1;
    }
    Ok(name)
}

/// Stores the new route and the new task of a child that goes on. Returns the dispatch number of its job and its name.
pub(in crate::runtime_bridge) fn touch_resumed_child_session(
    dispatcher: &Dispatcher,
    sid: &str,
    run: ChildRun<'_>,
    readonly: bool,
    brief: &str,
    task_summary: &str,
) -> Result<(Option<u64>, String)> {
    let news = run.settings(readonly, brief, task_summary);
    let features = serde_json::to_string(run.features)?;
    let (tier, thinking) = (tier_to_str(run.tier), thinking_to_str(run.thinking));
    let (sid, provider, model) = (sid.to_owned(), run.provider.to_owned(), run.model.to_owned());
    let (job, now) = (run.job, auth::now_ms());
    let write = move |tx: &Transaction<'_>| {
        let stored: String =
            tx.query_row("SELECT settings_json FROM session WHERE id=?1 AND state<>'deleted'", [&sid], |r| r.get(0))?;
        let mut settings: Settings = serde_json::from_str(&stored).unwrap_or_default();
        settings.remove("api_child");
        settings.extend(news);
        let name = settings.get("subagent_name").and_then(Value::as_str).map(str::to_owned);
        let name = name.unwrap_or_else(|| legacy_child_name(&sid));
        settings.insert("subagent_name".into(), json!(name));
        let settings = Value::Object(settings).to_string();
        tx.execute(
            "UPDATE session SET active_tier=?2, backend_id=?3, model_id=?4, current_thinking=?5, features_json=?6,
                settings_json=?7, updated_at_ms=?8
             WHERE id=?1",
            (&sid, tier, &provider, &model, thinking, &features, &settings, now),
        )?;
        // The results of earlier runs that nobody has read are obsolete from here on. A resume in the foreground has no
        // job that would settle them later.
        tx.execute(
            "UPDATE job_notification SET delivered_at=?2, payload=json_set(payload,'$.superseded',json('true'))
             WHERE session_id=(SELECT parent_session_id FROM session WHERE id=?1)
               AND kind='job.subagent' AND delivered_at IS NULL AND json_extract(payload,'$.child_id')=?1",
            (&sid, now),
        )?;
        Ok((job.map(|job| job.insert(tx, now)).transpose()?, name))
    };
    dispatcher.commit(move |store| store.write_with(move |tx, _| write(tx)).map_err(Error::from))
}

/// A child that a resume means, with the route of its last run.
pub(in crate::runtime_bridge) struct ResumableChild {
    pub child_id: String,
    /// None: the child is from before children had a session row.
    pub parent_session_id: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    pub readonly: bool,
    pub trigger_reason: Option<String>,
    /// All that is left of a child without a row: what its parent saw of it.
    pub legacy_events: Vec<(String, String, i64)>,
}

/// The child of `parent` with this id or this name.
pub(in crate::runtime_bridge) fn lookup_resumable_child(
    store: &Store,
    parent: &str,
    selector: &str,
) -> std::result::Result<ResumableChild, String> {
    let found = store.read_with(|c| {
        let id = child_id(c, parent, selector)?;
        let child = match child_with_row(c, parent, &id)? {
            Some(child) if child.parent_session_id.as_deref() != Some(parent) => {
                return Ok(Err(format!(
                    "CROSS_PARENT_SUBAGENT_RESUME: subagent '{id}' does not belong to parent session '{parent}'"
                )))
            }
            Some(child) => Some(child),
            None => child_without_row(c, parent, &id)?,
        };
        Ok(child.ok_or_else(|| format!("UNKNOWN_SUBAGENT_ID: subagent '{id}' was not found")))
    });
    found.map_err(|error| error.to_string())?
}

/// An id stands for itself. A name is that of a child with a row, or the one made up for a child without.
fn child_id(c: &Connection, parent: &str, selector: &str) -> Stored<String> {
    Ok(c.query_row(
        "SELECT COALESCE(
            (SELECT id FROM session WHERE id=?1),
            (SELECT id FROM session WHERE parent_session_id=?2 AND state<>'deleted'
             AND COALESCE(json_extract(settings_json,'$.subagent_name'), '旧子代理#' || substr(id,-12))=?1 COLLATE NOCASE
             ORDER BY created_at_ms, rowid LIMIT 1),
            (SELECT json_extract(payload_json,'$.child_id') FROM event
             WHERE stream_id=?2 AND type='subagent.started'
               AND ?1='旧子代理#' || substr(json_extract(payload_json,'$.child_id'),-12)
             ORDER BY seq LIMIT 1),
            ?1)",
        (selector, parent),
        |row| row.get(0),
    )?)
}

fn child_with_row(c: &Connection, parent: &str, id: &str) -> Stored<Option<ResumableChild>> {
    // The card of a team member binds its route when it is admitted. A resume goes on with that of the last job.
    let mut q = c.prepare_cached(
        "WITH previous AS (SELECT j.spec_json AS route FROM job j
             WHERE j.session_id=?2 AND j.kind='subagent' AND json_extract(j.spec_json,'$.child_id')=?1
               AND EXISTS (SELECT 1 FROM team_card WHERE child=?1) ORDER BY j.rowid DESC LIMIT 1)
         SELECT parent_session_id,COALESCE(json_extract(route,'$.tier'),json_extract(settings_json,'$.tier'),active_tier),
             COALESCE(json_extract(route,'$.provider_id'),backend_id),COALESCE(json_extract(route,'$.model_id'),model_id),
             COALESCE(json_extract(route,'$.thinking'),current_thinking),settings_json
         FROM session LEFT JOIN previous ON TRUE WHERE id=?1 AND state<>'deleted'",
    )?;
    let child = q.query_row((id, parent), |row| {
        let settings: Value = serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default();
        Ok(ResumableChild {
            child_id: id.to_owned(),
            parent_session_id: row.get(0)?,
            provider_id: row.get(2)?,
            model_id: row.get(3)?,
            tier: stored_tier(&row.get::<_, String>(1)?),
            thinking: stored_thinking(&row.get::<_, String>(4)?),
            readonly: settings["readonly"].as_bool().unwrap_or(true),
            trigger_reason: settings["trigger_reason"].as_str().map(str::to_owned),
            legacy_events: Vec::new(),
        })
    });
    Ok(child.optional()?)
}

/// A child from before children had a session row. Its route is that of the parent, corrected by its events.
fn child_without_row(c: &Connection, parent: &str, id: &str) -> Stored<Option<ResumableChild>> {
    let mut q = c.prepare_cached(
        "SELECT type, payload_json, at_ms FROM event
         WHERE stream_id = ?1 AND type IN ('subagent.started','subagent.completed','subagent.failed','tool.state')
           AND (type <> 'tool.state' OR json_extract(payload_json,'$.name') = 'subagent')
           AND json_extract(payload_json,'$.child_id') = ?2
         ORDER BY seq",
    )?;
    let events = q.query_map((parent, id), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let legacy_events: Vec<(String, String, i64)> = events.collect::<rusqlite::Result<_>>()?;
    if legacy_events.is_empty() {
        return Ok(None);
    }
    let mut child = c.query_row(
        "SELECT active_tier, backend_id, model_id, current_thinking FROM session WHERE id=?1",
        [parent],
        |row| {
            Ok(ResumableChild {
                child_id: id.to_owned(),
                parent_session_id: None,
                provider_id: row.get(1)?,
                model_id: row.get(2)?,
                tier: stored_tier(&row.get::<_, String>(0)?),
                thinking: stored_thinking(&row.get::<_, String>(3)?),
                readonly: true,
                trigger_reason: None,
                legacy_events: Vec::new(),
            })
        },
    )?;
    for (_, raw, _) in &legacy_events {
        let Ok(event) = serde_json::from_str::<Value>(raw) else { continue };
        let text = |key: &str| event[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
        child.tier = serde_json::from_value(event["tier"].clone()).unwrap_or(child.tier);
        child.thinking = serde_json::from_value(event["thinking"].clone()).unwrap_or(child.thinking);
        child.provider_id = text("provider").unwrap_or(child.provider_id);
        child.model_id = text("model").unwrap_or(child.model_id);
        child.readonly = event["readonly"].as_bool().unwrap_or(child.readonly);
        child.trigger_reason = text("trigger_reason").or(child.trigger_reason);
    }
    Ok(Some(ResumableChild { legacy_events, ..child }))
}

fn stored_tier(raw: &str) -> Tier {
    serde_json::from_value(json!(raw)).unwrap_or(Tier::Med)
}

fn stored_thinking(raw: &str) -> ThinkingLevel {
    serde_json::from_value(json!(raw)).unwrap_or(ThinkingLevel::Medium)
}
