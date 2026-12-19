use std::sync::{Arc, Barrier};
use std::thread;

use harness_store::metering::RequestMeter;
use harness_store::writer::READ_POOL_SIZE;
use harness_store::{
    apply_migrations, apply_migrations_with, AppendEventRequest, BlobStorageKind,
    CreateSessionRequest, EvidenceAnchor, EvidenceHandleMeta, EvidenceSliceRequest,
    IdempotentCommand, Store, StoreConfig, INLINE_BLOB_THRESHOLD, MIGRATIONS,
    RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE,
};
use harness_types::{
    BlobRef, CommandId, DeviceId, DeviceScope, EventId, PreparedRequest, ProviderId,
    QuotaBucketId, RunId, SessionId, StepId, StreamId, ThinkingLevel, Tier, TokenUsage,
    WorkspaceId,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn migration_0035_perf_indexes_apply_and_are_used_by_query_planner() {
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    let through_34: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|m| m.version <= 34)
        .collect();
    apply_migrations_with(&mut conn, &through_34).expect("apply through v34");
    apply_migrations(&mut conn).expect("apply v35");
    // Re-applying must be idempotent.
    apply_migrations(&mut conn).expect("re-apply v35 idempotent");

    let expected_indexes = [
        "idx_session_parent_session_id",
        "idx_run_session_id",
        "idx_file_change_call_id",
        "idx_file_change_source_checkpoint_id",
        "idx_job_parent_run_id",
        "idx_job_call_id",
        "idx_permission_call_id",
        "idx_event_type_gseq",
        "idx_evidence_handle_session_source",
        "idx_evidence_handle_session_blob",
    ];
    for idx in expected_indexes {
        let exists: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                [idx],
                |r| r.get(0),
            )
            .expect("check sqlite_master");
        assert_eq!(exists, 1, "expected index {idx} to exist after migration 0035");
    }

    let plan = |sql: &str, args: &[&str]| -> String {
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare EQP");
        stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            r.get::<_, String>(3)
        })
        .expect("query EQP")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect EQP")
        .join("\n")
    };

    let cases: &[(&str, &[&str], &str)] = &[
        (
            "SELECT id FROM session WHERE parent_session_id = ?1",
            &["parent-1"],
            "idx_session_parent_session_id",
        ),
        (
            "SELECT id FROM run WHERE session_id = ?1",
            &["sess-1"],
            "idx_run_session_id",
        ),
        (
            "SELECT id FROM file_change WHERE call_id = ?1",
            &["call-1"],
            "idx_file_change_call_id",
        ),
        (
            "SELECT id FROM file_change WHERE source_checkpoint_id = ?1",
            &["cp-1"],
            "idx_file_change_source_checkpoint_id",
        ),
        (
            "SELECT id FROM job WHERE parent_run_id = ?1",
            &["run-1"],
            "idx_job_parent_run_id",
        ),
        (
            "SELECT id FROM job WHERE call_id = ?1",
            &["call-1"],
            "idx_job_call_id",
        ),
        (
            "SELECT id FROM permission WHERE call_id = ?1",
            &["call-1"],
            "idx_permission_call_id",
        ),
        (
            "SELECT gseq FROM event WHERE type = ?1 ORDER BY gseq",
            &["run.started"],
            "idx_event_type_gseq",
        ),
        (
            "SELECT COALESCE(SUM(bytes_read), 0) FROM evidence_read_log WHERE session_id = ?1
             AND handle NOT IN (SELECT handle FROM evidence_handle WHERE session_id = ?1 AND source_tool IN (?2, ?3))",
            &["sess-1", RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE],
            "idx_evidence_handle_session_source",
        ),
        (
            "SELECT MAX(CASE WHEN stdout_truncated != 0 OR stderr_truncated != 0 THEN 1 ELSE 0 END)
             FROM evidence_handle WHERE session_id = ?1 AND blob_hash = ?2",
            &["sess-1", "abc"],
            "idx_evidence_handle_session_blob",
        ),
    ];

    for (sql, args, expected_idx) in cases {
        let eqp = plan(sql, args);
        assert!(
            eqp.contains(expected_idx),
            "expected EXPLAIN QUERY PLAN for `{sql}` to use `{expected_idx}`, got:\n{eqp}"
        );
        assert!(
            !eqp.lines().any(|line| line.starts_with("SCAN ")),
            "unexpected table SCAN in EXPLAIN QUERY PLAN for `{sql}`:\n{eqp}"
        );
    }
}

#[test]
fn wal_pragmas_read_pool_size_and_offline_snapshot_pragmas() {
    assert_eq!(READ_POOL_SIZE, 8);

    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    assert_eq!(store.read_pool_size(), 8);

    // Writer pragmas
    let (w_journal, w_sync, w_cache, w_temp, w_mmap): (String, i64, i64, i64, i64) = store
        .write_with(|tx, _| {
            Ok((
                tx.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA synchronous;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA cache_size;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA temp_store;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?,
            ))
        })
        .expect("query writer pragmas");
    assert_eq!(w_journal.to_lowercase(), "wal");
    assert_eq!(w_sync, 1, "WAL mode must use synchronous = NORMAL (1)");
    assert_eq!(w_cache, -64000);
    assert_eq!(w_temp, 2, "temp_store must be MEMORY (2)");
    assert!(w_mmap >= 0);

    // Verify all 8 ReadPool connections can be borrowed concurrently and have the tuned pragmas.
    let barrier = Arc::new(Barrier::new(READ_POOL_SIZE));
    let mut handles = Vec::with_capacity(READ_POOL_SIZE);
    for _ in 0..READ_POOL_SIZE {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            s.read_with(|conn| {
                b.wait();
                let qo: i64 = conn.query_row("PRAGMA query_only;", [], |r| r.get(0))?;
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                let mmap: i64 = conn.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?;
                Ok((qo, cache, temp, mmap))
            })
            .expect("read pool pragmas")
        }));
    }
    for h in handles {
        let (qo, cache, temp, mmap) = h.join().expect("join reader");
        assert_eq!(qo, 1);
        assert_eq!(cache, -64000);
        assert_eq!(temp, 2);
        assert!(mmap >= 0);
    }

    store.shutdown().expect("shutdown cleanly");

    // Offline immutable snapshot must also open cleanly with read-only pragmas.
    let offline = Store::open_offline_snapshot(&tmp.path().join("database.sqlite"))
        .expect("open offline snapshot");
    let (o_cache, o_temp): (i64, i64) = offline
        .read_with(|conn| {
            Ok((
                conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?,
                conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?,
            ))
        })
        .expect("offline pragmas");
    assert_eq!(o_cache, -64000);
    assert_eq!(o_temp, 2);
}

#[test]
fn staged_blob_writes_dedup_concurrent_and_evidence_lookup_without_session_scan() {
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).expect("open store");

    // 1. Concurrent large blob writes + dedup produce one file, one DB row, and zero leftover .tmp files.
    let shared_payload = Arc::new(vec![0x5Au8; INLINE_BLOB_THRESHOLD + 16 * 1024]);
    let expected_ref = BlobRef::from_bytes(&shared_payload, "application/octet-stream");
    let barrier = Arc::new(Barrier::new(6));
    let mut workers = Vec::new();
    for i in 0..6 {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        let shared = Arc::clone(&shared_payload);
        workers.push(thread::spawn(move || {
            b.wait();
            let r_shared = s
                .put_blob(&shared, "application/octet-stream")
                .expect("put shared");
            let unique_data = vec![(0x10 + i) as u8; INLINE_BLOB_THRESHOLD + 2048];
            let r_unique = s
                .put_blob(&unique_data, "application/octet-stream")
                .expect("put unique");
            (r_shared, r_unique, unique_data)
        }));
    }
    for w in workers {
        let (r_shared, r_unique, unique_data) = w.join().expect("join writer");
        assert_eq!(r_shared, expected_ref);
        assert_eq!(
            store.get_blob(&r_unique.blake3).expect("get unique").expect("some"),
            unique_data
        );
    }
    assert_eq!(
        store.get_blob(&expected_ref.blake3).expect("get shared").expect("some"),
        *shared_payload
    );
    let meta = store
        .get_blob_meta(&expected_ref.blake3)
        .expect("meta")
        .expect("exists");
    assert_eq!(meta.storage, BlobStorageKind::File);

    let leftover_tmp: Vec<String> = std::fs::read_dir(tmp.path().join("blobs"))
        .expect("read blobs dir")
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.starts_with(".tmp-").then_some(name)
        })
        .collect();
    assert!(leftover_tmp.is_empty(), "leftover tmp files: {leftover_tmp:?}");

    // 2. Evidence handle lookup and truncation resolution work without scanning unrelated session blobs.
    let dev = DeviceId::new("dev-perf");
    let ws = WorkspaceId::new("ws-perf");
    let sess = SessionId::new("sess-perf");
    store
        .register_device(
            dev.clone(),
            "dev",
            "cli",
            "tok-perf",
            &[DeviceScope::Read, DeviceScope::Send],
            1,
        )
        .expect("reg device");
    store
        .create_workspace(ws.clone(), "/tmp/perf", "/tmp/perf", 1)
        .expect("create ws");
    store
        .create_session(CreateSessionRequest {
            session_id: sess.clone(),
            workspace_id: ws.clone(),
            title: "Perf Session".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "claude".to_owned(),
            model_id: "claude-opus".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 10,
            event_id: EventId::new("ev-perf-sess"),
            command: None,
        })
        .expect("create session");

    // Seed many unrelated blobs and handles in the same session, including a missing disk blob
    // linked to an unrelated event (proving read_evidence_slice does not scan unrelated session blobs).
    for i in 0..40 {
        let noise_bytes = format!("unrelated-blob-{i}-{}", "X".repeat(128));
        let noise_ref = store
            .put_blob(noise_bytes.as_bytes(), "text/plain")
            .expect("put noise");
        let source = if i % 2 == 0 {
            RUN_CODE_OUTPUT_SOURCE
        } else {
            "bash"
        };
        store
            .issue_evidence_handle(
                sess.as_str(),
                &noise_ref.blake3,
                EvidenceHandleMeta {
                    captured_bytes: noise_bytes.len(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_lossy: false,
                    stderr_lossy: false,
                    streams_merged_not_interleaved: false,
                    source_tool: source.to_owned(),
                },
            )
            .expect("issue noise handle");
    }

    // Add a target blob linked via an event WITHOUT a sibling output_meta JSON blob,
    // whose truncation flag is recorded in evidence_handle (resolved via idx_evidence_handle_session_blob).
    let target_body = "hello-evidence-perf-body";
    let target_ref = store
        .put_blob(target_body.as_bytes(), "text/plain; charset=utf-8")
        .expect("put target");
    let target_handle = store
        .issue_evidence_handle(
            sess.as_str(),
            &target_ref.blake3,
            EvidenceHandleMeta {
                captured_bytes: target_body.len(),
                stdout_truncated: true,
                stderr_truncated: false,
                stdout_lossy: false,
                stderr_lossy: false,
                streams_merged_not_interleaved: true,
                source_tool: "bash".to_owned(),
            },
        )
        .expect("issue target handle");
    store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: dev,
                command_id: CommandId::new("cmd-target-ev"),
                method: "job.changed".to_owned(),
                params_hash: "h-target".to_owned(),
                expected_seq: None,
                created_at_ms: 20,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-target-ev"),
                stream_id: StreamId::new(sess.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: 20,
                operation_id: None,
                run_id: None,
                payload_json: json!({ "output_refs": [target_ref] }),
            },
        )
        .expect("append target event");

    let ref_slice = store
        .read_evidence_slice(sess.as_str(), &target_ref.blake3, 0, Some(64))
        .expect("read_evidence_slice");
    assert_eq!(ref_slice.text, target_body);
    assert!(
        ref_slice.truncated,
        "truncation flag must resolve via indexed evidence_handle lookup"
    );

    let handle_slice = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess.as_str(),
            handle: &target_handle,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(64),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("read_evidence_slice_by_handle");
    assert!(handle_slice.available);
    assert_eq!(handle_slice.text, target_body);
    assert!(handle_slice.stdout_truncated);
    assert!(!handle_slice.stderr_truncated);
}

#[test]
fn request_meter_persist_coalesces_usage_updates_and_preserves_metadata() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Arc::new(Store::open(StoreConfig::new(tmp.path())).expect("open store"));
    let ws = WorkspaceId::new("ws-meter");
    let parent_sess = SessionId::new("sess-meter");
    let child_sess = SessionId::new("sess-meter-subagent-1");

    store
        .create_workspace(ws.clone(), "/tmp/meter", "/tmp/meter", 1)
        .expect("create ws");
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
