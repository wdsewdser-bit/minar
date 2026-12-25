//! Frequent queries use the indexes that migrations add.

use harness_store::{
    apply_migrations, apply_migrations_with, MIGRATIONS, RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE,
};
use rusqlite::Connection;

#[test]
fn running_state_check_seeks_the_terminal_event_by_run() {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_migrations(&mut conn).unwrap();
    let mut statement = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?1 AND e.type='run.started'
             AND NOT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished'))",
        )
        .unwrap();
    let plan: Vec<String> =
        statement.query_map(["stream"], |row| row.get(3)).unwrap().collect::<Result<_, _>>().unwrap();
    assert!(plan.iter().any(|step| step.contains("event_run_finished (stream_id=? AND run_id=?)")), "{plan:?}");
}

#[test]
fn the_query_planner_uses_the_performance_indexes() {
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    let through_34: Vec<_> = MIGRATIONS.iter().copied().filter(|m| m.version <= 34).collect();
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
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)", [idx], |r| {
                r.get(0)
            })
            .expect("check sqlite_master");
        assert_eq!(exists, 1, "expected index {idx} to exist after migration 0035");
    }

    let plan = |sql: &str, args: &[&str]| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("prepare EQP");
        stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| r.get::<_, String>(3))
            .expect("query EQP")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect EQP")
            .join("\n")
    };

    let cases: &[(&str, &[&str], &str)] = &[
        ("SELECT id FROM session WHERE parent_session_id = ?1", &["parent-1"], "idx_session_parent_session_id"),
        ("SELECT id FROM run WHERE session_id = ?1", &["sess-1"], "idx_run_session_id"),
        ("SELECT id FROM file_change WHERE call_id = ?1", &["call-1"], "idx_file_change_call_id"),
        (
            "SELECT id FROM file_change WHERE source_checkpoint_id = ?1",
            &["cp-1"],
            "idx_file_change_source_checkpoint_id",
        ),
        ("SELECT id FROM job WHERE parent_run_id = ?1", &["run-1"], "idx_job_parent_run_id"),
        ("SELECT id FROM job WHERE call_id = ?1", &["call-1"], "idx_job_call_id"),
        ("SELECT id FROM permission WHERE call_id = ?1", &["call-1"], "idx_permission_call_id"),
        ("SELECT gseq FROM event WHERE type = ?1 ORDER BY gseq", &["run.started"], "idx_event_type_gseq"),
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
