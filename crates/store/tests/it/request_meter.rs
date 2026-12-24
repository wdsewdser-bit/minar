//! What the request meter stores.

use std::sync::Arc;

use harness_store::metering::RequestMeter;
use harness_store::{CreateSessionRequest, Store, StoreConfig};
use harness_types::{
    EventId, PreparedRequest, ProviderId, QuotaBucketId, RunId, SessionId, StepId, ThinkingLevel, Tier, TokenUsage,
    WorkspaceId,
};
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn the_request_meter_merges_usage_updates_and_keeps_their_metadata() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Arc::new(Store::open(StoreConfig::new(tmp.path())).expect("open store"));
    let ws = WorkspaceId::new("ws-meter");
    let parent_sess = SessionId::new("sess-meter");
    let child_sess = SessionId::new("sess-meter-subagent-1");

    store.create_workspace(ws.clone(), "/tmp/meter", "/tmp/meter", 1).expect("create ws");
    store
        .create_session(CreateSessionRequest {
            session_id: parent_sess.clone(),
            workspace_id: ws.clone(),
            title: "Meter Parent".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "openai".to_owned(),
            model_id: "gpt-5".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 10,
            event_id: EventId::new("ev-meter-parent"),
            command: None,
        })
        .expect("create parent");

    // Seed a child subagent session to test purpose = "subagent" cost_policy_json update.
    store
        .write_with({
            let ws_id = ws.as_str().to_owned();
            let parent_id = parent_sess.as_str().to_owned();
            let child_id = child_sess.as_str().to_owned();
            move |tx, _| {
                tx.execute(
                    "INSERT INTO stream(id, kind, last_seq) VALUES (?1, 'session', 0)",
                    [&child_id],
                )?;
                tx.execute(
                    "INSERT INTO session(id, workspace_id, parent_session_id, title, baseline_tier, active_tier, backend_id, model_id, features_json, policy_json, settings_json, state, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, 'Child', 'low', 'low', 'openai', 'gpt-5-mini', '{}', '{}', '{}', 'idle', 11, 11)",
                    params![child_id, ws_id, parent_id],
                )?;
                Ok(())
            }
        })
        .expect("create child session");

    let make_req = |session: &SessionId, run: &str, step: &str| PreparedRequest {
        session_id: session.clone(),
        run_id: RunId::new(run),
        step_id: StepId::new(step),
        provider_id: ProviderId::new("openai"),
        model_id: "gpt-5".to_owned(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("openai:default"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: Value::Null,
        max_output_tokens: 1024,
    };

    // 1. Main request with route, account, partial, service tier, response observation, checkpoint & drop.
    let main_req = make_req(&parent_sess, "run-main-1", "step-1");
    let acct_hex = "a".repeat(64);
    {
        let mut meter = RequestMeter::new(Some(Arc::clone(&store)), &main_req, 1);
        meter.observe_effective_route(&json!({
            "provider_id": "chatgpt",
            "effective_model_id": "gpt-5-codex",
            "kind": "chatgpt",
            "route": "subscription",
            "billing_profile": "chatgpt_subscription",
            "quota_bucket_id": "chatgpt:sub"
        }));
        meter.observe_effective_account(Some(&acct_hex));
        meter.observe_response(
            &json!({
                "id_hash": "b".repeat(64),
                "phase": "direct",
                "counters": {"input": 100, "output": 50}
            }),
            std::iter::empty(),
        );
        meter.usage = Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 20,
            cache_write_tokens: 10,
            cache_write_known: true,
            cache_write_5m_tokens: Some(10),
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            reasoning_tokens: Some(5),
            quota_bucket_id: Some(QuotaBucketId::new("openai:default")),
        });
        meter.usage_is_partial = true;
        meter.service_tier = Some("priority".to_owned());
        meter.requested_service_tier = Some("priority".to_owned());
        meter.checkpoint();
        // Drop triggers final persist(false) which also writes dispatch_ms & response_samples.
    }

    let (native_raw, policy_raw, bucket, source): (String, String, String, String) = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT native_json, cost_policy_json, quota_bucket_id, source
                 FROM usage WHERE run_id = 'run-main-1' AND request_key = 'step-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(Into::into)
        })
        .expect("query main usage");
    let native: Value = serde_json::from_str(&native_raw).expect("parse native_json");
    assert_eq!(source, "reported");
    assert_eq!(bucket, "chatgpt:sub");
    assert_eq!(policy_raw, "{}");
    assert_eq!(native["requested_route"]["provider_id"], "openai");
    assert_eq!(native["effective_route"]["provider_id"], "chatgpt");
    assert_eq!(native["effective_route"]["model_id"], "gpt-5-codex");
    assert_eq!(native["effective_account_ref"], acct_hex);
    assert_eq!(native["partial"], true);
    assert_eq!(native["service_tier"], "priority");
    assert_eq!(native["requested_service_tier"], "priority");
    assert!(native["dispatch_ms"].as_i64().is_some());
    assert!(native["response_samples"].is_object());

    // Verify usage.recorded event was published by checkpoint().
    let usage_events: i64 = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM event WHERE stream_id = ?1 AND type = 'usage.recorded'",
                [parent_sess.as_str()],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .expect("count usage events");
    assert_eq!(usage_events, 1);

    // 2. Subagent request sets cost_policy_json billable=false, covered_by=parent_subagent_aggregate.
    let sub_req = make_req(&child_sess, "run-sub-1", "step-sub");
    {
        let mut meter = RequestMeter::new(Some(Arc::clone(&store)), &sub_req, 1);
        meter.usage = Some(TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_known: false,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            reasoning_tokens: None,
            quota_bucket_id: None,
        });
    }
    let sub_policy_raw: String = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT cost_policy_json FROM usage WHERE run_id = 'run-sub-1' AND request_key = 'step-sub'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .expect("query subagent policy");
    let sub_policy: Value = serde_json::from_str(&sub_policy_raw).expect("parse sub policy");
    assert_eq!(sub_policy["billable"], false);
    assert_eq!(sub_policy["covered_by"], "parent_subagent_aggregate");

    // 3. Shadow consult persists into prefetch usage row cleanly in one upsert.
    let shadow_req = make_req(&parent_sess, "run-shadow-ignored", "shadow-step");
    {
        let mut meter = RequestMeter::shadow_consult(Some(Arc::clone(&store)), &shadow_req);
        meter.usage_is_partial = true;
    }
    let shadow_native_raw: String = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT native_json FROM usage WHERE run_id = 'sess-meter:shadow-step' AND request_key = 'shadow-step'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .expect("query shadow usage");
    let shadow_native: Value = serde_json::from_str(&shadow_native_raw).expect("parse shadow");
    assert_eq!(shadow_native["shadow_consult"], true);
    assert_eq!(shadow_native["consult_model"], "gpt-5");
    assert_eq!(shadow_native["partial"], true);
}
