//! 会话运行状态判断要按 run 直接命中终态事件 / The running-state check must seek a run's terminal event.
use harness_store::migrate::apply_migrations;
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
    let plan: Vec<String> = statement
        .query_map(["stream"], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step.contains("event_run_finished (stream_id=? AND run_id=?)")),
        "{plan:?}"
    );
}
