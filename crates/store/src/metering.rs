//! Cost ledger helpers. Call inside the owning write transaction; errors must propagate.
use harness_types::TokenUsage;
use rusqlite::{params, Transaction};
use serde_json::{json, Value};

pub use crate::request_meter::{EffectiveUsageRoute, RequestMeter};
use crate::{CachedSql, StoreError};

/// Request identity is stable across updates/replay; no tool.state/prefetch mirrors are billed.
pub fn record_usage_in_tx(
    tx: &Transaction<'_>,
    run: &str,
    key: &str,
    purpose: &str,
    provider: &str,
    model: &str,
    quota: &str,
    usage: Option<&TokenUsage>,
    at: i64,
) -> Result<(), StoreError> {
    let native_json = json!({"usage":usage,"provider":provider,"model":model,"purpose":purpose}).to_string();
    upsert_usage_in_tx(tx, run, key, purpose, provider, model, quota, usage, at, &native_json, false)
}

pub(crate) fn upsert_usage_in_tx(
    tx: &Transaction<'_>,
    run: &str,
    key: &str,
    purpose: &str,
    provider: &str,
    model: &str,
    quota: &str,
    usage: Option<&TokenUsage>,
    at: i64,
    native_json: &str,
    mark_subagent_non_billable: bool,
) -> Result<(), StoreError> {
    let integer = |n: u64| n.min(i64::MAX as u64) as i64;
    let initial_cost_policy = if mark_subagent_non_billable {
        r#"{"billable":false,"covered_by":"parent_subagent_aggregate"}"#
    } else {
        "{}"
    };
    tx.execute_cached(
        "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_write_5m,cache_write_1h,cache_read,output_total,reasoning_output_subset,native_json,cost_policy_json,finalized_at_ms,purpose,provider_id,model_id,cache_write_total,cache_write_30m,cache_write_12h)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
         ON CONFLICT(run_id,request_key) DO UPDATE SET
           source=excluded.source,
           input_uncached=excluded.input_uncached,
           cache_write_5m=excluded.cache_write_5m,
           cache_write_1h=excluded.cache_write_1h,
           cache_write_30m=excluded.cache_write_30m,
           cache_write_12h=excluded.cache_write_12h,
           cache_read=excluded.cache_read,
           output_total=excluded.output_total,
           reasoning_output_subset=excluded.reasoning_output_subset,
           native_json=excluded.native_json,
           cost_policy_json=CASE
             WHEN ?21 THEN json_set(usage.cost_policy_json,'$.billable',json('false'),'$.covered_by','parent_subagent_aggregate')
             ELSE usage.cost_policy_json
           END,
           finalized_at_ms=excluded.finalized_at_ms,
           provider_id=CASE WHEN excluded.purpose='main' THEN excluded.provider_id ELSE usage.provider_id END,
           model_id=excluded.model_id,
           cache_write_total=excluded.cache_write_total,
           quota_bucket_id=excluded.quota_bucket_id",
        params![
            format!("usage:{run}:{key}"),
            run,
            key,
            usage
                .and_then(|u| u.quota_bucket_id.as_ref())
                .map(|q| q.as_str())
                .unwrap_or(quota),
            if usage.is_some() { "reported" } else { "unknown" },
            usage.map(|u| integer(u.input_tokens)),
            usage.and_then(|u| u.cache_write_5m_tokens).map(integer),
            usage.and_then(|u| u.cache_write_1h_tokens).map(integer),
            usage.map(|u| integer(u.cache_read_tokens)),
            usage.map(|u| integer(u.output_tokens)),
            usage.and_then(|u| u.reasoning_tokens).map(integer),
            native_json,
            initial_cost_policy,
            at,
            purpose,
            provider,
            model,
            usage
                .filter(|u| u.cache_write_known)
                .map(|u| integer(u.cache_write_tokens)),
            usage
                .filter(|u| u.cache_write_known)
                .and_then(|u| u.cache_write_30m_tokens)
                .map(integer),
            usage
                .filter(|u| u.cache_write_known)
                .and_then(|u| u.cache_write_12h_tokens)
                .map(integer),
            mark_subagent_non_billable,
        ],
    )?;
    Ok(())
}

/// Project lifecycle events atomically with their durable event (also accepts legacy minimal payloads).
pub fn project_event_in_tx(
    tx: &Transaction<'_>,
    sid: &str,
    kind: &str,
    run: Option<&str>,
    p: &Value,
    at: i64,
) -> Result<(), StoreError> {
    if kind == "run.started" {
        let Some(rid) = run.or_else(|| p["run_id"].as_str()) else {
            eprintln!("metering legacy run.started for {sid} has no run id; cannot attribute usage");
            return Ok(());
        };
        tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
            SELECT ?1,id,epoch_no,COALESCE(?3,active_tier),COALESCE(?4,backend_id),COALESCE(?5,model_id),COALESCE(?6,'off'),'running',?7,?8,?9 FROM session WHERE id=?2
            ON CONFLICT(id) DO NOTHING",
            params![rid,sid,p["tier"].as_str(),p["backend"].as_str(),p["model"].as_str(),p["thinking"].as_str(),p["budget_ref"].to_string(),p["authorization_ref"].to_string(),at])?;
        tx.execute_cached(
            "UPDATE job SET parent_run_id=?1 WHERE session_id=?2 AND kind='subagent' AND parent_run_id IS NULL
            AND json_extract(spec_json,'$.origin_run_id')=?1",
            (rid, sid),
        )?;
    } else if kind == "run.finished" {
        if let Some(rid) = run.or_else(|| p["run_id"].as_str()) {
            tx.execute_cached(
                "UPDATE run SET state=?2,ended_at_ms=?3 WHERE id=?1",
                params![rid, p["status"].as_str().unwrap_or("uncertain"), at],
            )?;
            // A failed/cancelled turn before provider launch still has an explicit unknown row.
            let identity: Option<(String, String)> = {
                let mut q=tx.prepare_cached("SELECT backend_id,model_id FROM run WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM usage WHERE run_id=?1) AND NOT EXISTS(SELECT 1 FROM session WHERE id=run.session_id AND parent_session_id IS NOT NULL)")?;
                let mut rows = q.query([rid])?;
                rows.next()?.map(|r| Ok::<_, rusqlite::Error>((r.get(0)?, r.get(1)?))).transpose()?
            };
            if let Some((provider, model)) = identity {
                record_usage_in_tx(tx, rid, "unstarted", "main", &provider, &model, "unknown", None, at)?;
            }
        }
    } else if kind == "cache.keepalive" {
        let key =
            p["request_key"].as_str().ok_or_else(|| StoreError::InvalidArgument("keepalive missing key".into()))?;
        let rid = format!("{sid}:keepalive:{key}");
        let provider = p["provider"].as_str().unwrap_or("unknown");
        let model = p["model"].as_str().unwrap_or("unknown");
        let usage =
            if p["usage"].is_null() { None } else { Some(serde_json::from_value::<TokenUsage>(p["usage"].clone())?) };
        tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms) SELECT ?1,id,epoch_no,active_tier,?3,?4,?8,?5,'{}','{}',?6,?7 FROM session WHERE id=?2 ON CONFLICT(id) DO NOTHING",params![rid,sid,provider,model,p["status"].as_str().unwrap_or("failed"),at-p["duration_ms"].as_i64().unwrap_or(0),at,p["thinking"].as_str().unwrap_or("off")])?;
        record_usage_in_tx(tx, &rid, key, "cache_keepalive", provider, model, "unknown", usage.as_ref(), at)?;
        tx.execute_cached(
            "UPDATE usage SET native_json=?3,cost_policy_json=?4 WHERE run_id=?1 AND request_key=?2",
            params![rid, key, p.to_string(), json!({"cost_usd":p["cost_usd"],"basis":p["cost_basis"]}).to_string()],
        )?;
    } else if matches!(kind, "subagent.completed" | "subagent.failed") {
        project_subagent_usage_in_tx(
            tx,
            sid,
            p,
            at,
            Some(if kind == "subagent.completed" { "succeeded" } else { "failed" }),
        )?;
    }
    Ok(())
}

/// A private child has one aggregate ledger row on its parent's stream. Live
/// snapshots and the terminal event must use the same key, including on restart.
pub fn project_subagent_usage_in_tx(
    tx: &Transaction<'_>,
    sid: &str,
    p: &Value,
    at: i64,
    terminal_state: Option<&str>,
) -> Result<(), StoreError> {
    let call = p["call_id"].as_str().ok_or_else(|| StoreError::InvalidArgument("subagent missing call_id".into()))?;
    let key = p["usage_request_key"].as_str().unwrap_or(call);
    let rid = format!("{sid}:subagent:{key}");
    let purpose = if p["trigger"] == "prefetch" { "prefetch" } else { "subagent" };
    let provider = p["provider"].as_str().unwrap_or("unknown");
    let model = p["actual_model"].as_str().or_else(|| p["model"].as_str()).unwrap_or("unknown");
    let usage =
        if p["usage"].is_null() { None } else { Some(serde_json::from_value::<TokenUsage>(p["usage"].clone())?) };
    // This aggregate is not an active parent turn. Until settlement (or a
    // restart with no job to settle) its outcome is unknown.
    let changed = tx.execute_cached("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
        SELECT ?1,id,epoch_no,COALESCE(?3,'low'),?4,?5,'off',COALESCE(?6,'uncertain'),'{}','{}',?7,?8 FROM session WHERE id=?2
        ON CONFLICT(id) DO UPDATE SET state=excluded.state,ended_at_ms=excluded.ended_at_ms,
        model_id=CASE WHEN ?5='unknown' THEN run.model_id ELSE excluded.model_id END WHERE run.ended_at_ms IS NULL",
        params![rid,sid,p["tier"].as_str(),provider,model,terminal_state,at.saturating_sub(p["duration_ms"].as_i64().unwrap_or(0)),terminal_state.map(|_| at)])?;
    if terminal_state.is_none() && changed == 0 {
        return Ok(()); // Never reopen a settled dispatch with a late live sample.
    }
    // Crash recovery has no fresh counters; retain the last reported snapshot.
    if usage.is_none()
        && tx.query_row_cached(
            "SELECT EXISTS(SELECT 1 FROM usage WHERE run_id=?1 AND request_key=?2 AND source='reported')",
            params![rid, key],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(());
    }
    record_usage_in_tx(tx, &rid, key, purpose, provider, model, "subagent", usage.as_ref(), at)?;
    if terminal_state.is_none() || p["usage_partial"] == true {
        tx.execute_cached("UPDATE usage SET native_json=json_set(native_json,'$.partial',json('true')) WHERE run_id=?1 AND request_key=?2", params![rid,key])?;
    }
    Ok(())
}

/// Reported main-request tokens of one run, without keepalive, prefetch and subagent rows.
pub fn summarize_run_usage_in_tx(
    tx: &Transaction<'_>,
    run_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_run_usage(tx, run_id)
}

/// See [`summarize_run_usage_in_tx`]; also usable on a read connection.
pub fn summarize_run_usage(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_main_usage(conn, ONE_RUN, run_id)
}

/// The same totals over every run of a session, including the one in progress.
pub fn summarize_session_usage(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    summarize_main_usage(conn, SESSION_RUNS, session_id)
}

const ONE_RUN: &str = "run_id = ?1";
const SESSION_RUNS: &str = "run_id IN (SELECT id FROM run WHERE session_id = ?1)";

/// Totals of the reported main requests whose run matches `runs`, a condition on `run_id` taking `?1`.
///
/// The unary `+` keeps the planner off the `usage_purpose` index. The database has no table statistics, so
/// SQLite would otherwise pick that index and walk every main request of every session, and turns finish
/// inside the write transaction. Any query that finds usage by run needs the same guard.
fn main_usage_sql(runs: &str) -> String {
    format!(
        "SELECT
            COUNT(*),
            COALESCE(SUM(input_uncached), 0),
            COALESCE(SUM(output_total), 0),
            COALESCE(SUM(cache_read), 0),
            COUNT(cache_write_total),
            COALESCE(SUM(cache_write_total), 0)
         FROM usage
         WHERE {runs} AND +purpose = 'main' AND source = 'reported'"
    )
}

fn summarize_main_usage(
    conn: &rusqlite::Connection,
    runs: &str,
    id: &str,
) -> Result<Option<harness_types::TurnUsageSummary>, StoreError> {
    let (reported_rows, uncached, output, cache_read, known_write_rows, cache_write): (i64, i64, i64, i64, i64, i64) =
        conn.prepare_cached(&main_usage_sql(runs))?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    if reported_rows == 0 {
        return Ok(None);
    }
    let tokens = |sum: i64| u64::try_from(sum).unwrap_or(0);
    Ok(Some(harness_types::TurnUsageSummary::from_parts(
        tokens(uncached),
        tokens(output),
        tokens(cache_read),
        (known_write_rows > 0).then(|| tokens(cache_write)),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrate::apply_migrations(&mut db).unwrap();
        db
    }

    fn query_plan(db: &rusqlite::Connection, sql: &str) -> String {
        db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(["id"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n")
    }

    #[test]
    fn main_usage_totals_look_rows_up_by_run() {
        let db = db();
        for runs in [ONE_RUN, SESSION_RUNS] {
            let plan = query_plan(&db, &main_usage_sql(runs));
            assert!(plan.contains("(run_id=?)"), "{plan}");
            assert!(!plan.contains("usage_purpose"), "{plan}");
        }
    }

    #[test]
    fn session_usage_adds_up_the_main_requests_of_all_its_runs() {
        let db = db();
        db.execute_batch(
            "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('w','/w','/w',1);
             INSERT INTO stream(id,kind) VALUES ('s','session'),('other','session'),('new','session');
             INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                SELECT id,'w',id,'med','med','p','m','{}','{}','{}','idle',1,1 FROM stream WHERE kind='session';
             INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms) VALUES
                ('done','s',1,'med','p','m','off','succeeded','{}','{}',1),
                ('live','s',1,'med','p','m','off','running','{}','{}',2),
                ('elsewhere','other',1,'med','p','m','off','succeeded','{}','{}',1);
             INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,purpose,input_uncached,cache_read,cache_write_total,output_total,native_json,cost_policy_json,finalized_at_ms) VALUES
                ('1','done','a','q','reported','main',100,0,900,10,'{}','{}',1),
                ('2','done','b','q','reported','main',50,1950,NULL,20,'{}','{}',1),
                ('3','live','c','q','reported','main',50,2950,0,30,'{}','{}',2),
                ('4','live','keepalive','q','reported','cache_keepalive',7,7000,0,1,'{}','{}',2),
                ('5','live','child','q','reported','subagent',7,7000,0,1,'{}','{}',2),
                ('6','live','guess','q','estimated','main',7,7000,0,1,'{}','{}',2),
                ('7','elsewhere','d','q','reported','main',7,7000,0,1,'{}','{}',1);",
        )
        .unwrap();

        let usage = summarize_session_usage(&db, "s").unwrap().unwrap();
        assert_eq!((usage.uncached_input_tokens, usage.cache_read_tokens), (200, 4_900));
        assert_eq!((usage.cache_write_tokens, usage.output_tokens), (Some(900), 60));
        assert_eq!((usage.input_tokens, usage.cache_hit_rate), (6_000, 0.8167));

        let live = summarize_run_usage(&db, "live").unwrap().unwrap();
        assert_eq!(live.cache_hit_rate, 0.9833, "one turn alone reads differently");
        assert_eq!(summarize_session_usage(&db, "new").unwrap(), None);
    }
}
