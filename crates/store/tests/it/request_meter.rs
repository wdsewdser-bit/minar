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

const PARENT: &str = "sess-meter";
const CHILD: &str = "sess-meter-subagent-1";

/// A session and its subagent session.
fn open_store() -> (TempDir, Arc<Store>) {
    let tmp = TempDir::new().expect("tempdir");
    let store = Arc::new(Store::open(StoreConfig::new(tmp.path())).expect("open store"));
    let workspace = WorkspaceId::new("ws-meter");
    store.create_workspace(workspace.clone(), "/tmp/meter", "/tmp/meter", 1).expect("create workspace");
    store
        .create_session(CreateSessionRequest {
            session_id: SessionId::new(PARENT),
            workspace_id: workspace.clone(),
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
    store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id, kind, last_seq) VALUES (?1, 'session', 0)", [CHILD])?;
            tx.execute(
                "INSERT INTO session(id, workspace_id, parent_session_id, title, baseline_tier, active_tier, backend_id, model_id, features_json, policy_json, settings_json, state, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, 'Child', 'low', 'low', 'openai', 'gpt-5-mini', '{}', '{}', '{}', 'idle', 11, 11)",
                params![CHILD, workspace.as_str(), PARENT],
            )?;
            Ok(())
        })
        .expect("create child");
    (tmp, store)
}

fn request(session: &str, run: &str, step: &str) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new(session),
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
    }
}

/// native_json, cost_policy_json, quota bucket and source of the usage row of a request.
fn usage_row(store: &Store, run: &str, request_key: &str) -> (Value, Value, String, String) {
    let (native, policy, bucket, source): (String, String, String, String) = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT native_json, cost_policy_json, quota_bucket_id, source
                 FROM usage WHERE run_id = ?1 AND request_key = ?2",
                [run, request_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(Into::into)
        })
        .expect("usage row");
    (serde_json::from_str(&native).unwrap(), serde_json::from_str(&policy).unwrap(), bucket, source)
}

#[test]
fn a_request_is_one_row_with_its_real_route_account_and_service_tier() {
    let (_tmp, store) = open_store();
    let account = "a".repeat(64);
    let mut meter = RequestMeter::new(Some(Arc::clone(&store)), &request(PARENT, "run-main-1", "step-1"), 1);
    meter.observe_effective_route(&json!({
        "provider_id": "chatgpt",
        "effective_model_id": "gpt-5-codex",
        "kind": "chatgpt",
        "route": "subscription",
        "billing_profile": "chatgpt_subscription",
        "quota_bucket_id": "chatgpt:sub"
    }));
    meter.observe_effective_account(Some(&account));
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
    // The last write also stores dispatch_ms and response_samples.
    drop(meter);

    let (native, policy, bucket, source) = usage_row(&store, "run-main-1", "step-1");
    assert_eq!(source, "reported");
    assert_eq!(bucket, "chatgpt:sub");
    assert_eq!(policy, json!({}));
    assert_eq!(native["requested_route"]["provider_id"], "openai");
    assert_eq!(native["effective_route"]["provider_id"], "chatgpt");
    assert_eq!(native["effective_route"]["model_id"], "gpt-5-codex");
    assert_eq!(native["effective_account_ref"], account);
    assert_eq!(native["partial"], true);
    assert_eq!(native["service_tier"], "priority");
    assert_eq!(native["requested_service_tier"], "priority");
    assert!(native["dispatch_ms"].as_i64().is_some());
    assert!(native["response_samples"].is_object());

    // The checkpoint tells the page about the usage, the last write does not repeat it.
    let events: i64 = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM event WHERE stream_id = ?1 AND type = 'usage.recorded'",
                [PARENT],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .expect("count usage events");
    assert_eq!(events, 1);
}

#[test]
fn a_subagent_request_is_covered_by_the_total_of_its_parent() {
    let (_tmp, store) = open_store();
    let mut meter = RequestMeter::new(Some(Arc::clone(&store)), &request(CHILD, "run-sub-1", "step-sub"), 1);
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
    drop(meter);
    let (_, policy, _, _) = usage_row(&store, "run-sub-1", "step-sub");
    assert_eq!(policy["billable"], false);
    assert_eq!(policy["covered_by"], "parent_subagent_aggregate");
}

#[test]
fn a_shadow_consult_is_stored_in_a_run_of_its_own() {
    let (_tmp, store) = open_store();
    let shadow = request(PARENT, "run-shadow-ignored", "shadow-step");
    let mut meter = RequestMeter::shadow_consult(Some(Arc::clone(&store)), &shadow);
    meter.usage_is_partial = true;
    drop(meter);
    let (native, ..) = usage_row(&store, "sess-meter:shadow-step", "shadow-step");
    assert_eq!(native["shadow_consult"], true);
    assert_eq!(native["consult_model"], "gpt-5");
    assert_eq!(native["partial"], true);
}
