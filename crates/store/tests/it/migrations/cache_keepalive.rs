use rusqlite::Connection;
#[test]
fn migration_preserves_old_usage_rows_and_accepts_keepalive() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE run(id TEXT PRIMARY KEY);INSERT INTO run VALUES ('r')").unwrap();
    let init = include_str!("../../../migrations/0001_init.sql");
    let start = init.find("CREATE TABLE usage (").unwrap();
    let end = start
        + init[start..]
            .find(
                "
);",
            )
            .unwrap()
        + 3;
    c.execute_batch(&init[start..end]).unwrap();
    c.execute_batch(include_str!("../../../migrations/0005_metering.sql")).unwrap();
    c.execute("INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_read,tokens_saved_by_squash,native_json,cost_policy_json,finalized_at_ms,purpose,provider_id,model_id,cache_write_total) VALUES ('u','r','s','q','reported',12,8000,77,'{}','{}',42,'subagent','p','m',33)",[]).unwrap();
    c.execute_batch(include_str!("../../../migrations/0007_cache_keepalive.sql")).unwrap();
    assert_eq!(
        c.query_row(
            "SELECT input_uncached,cache_read,tokens_saved_by_squash,cache_write_total,purpose FROM usage",
            [],
            |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?
            ))
        )
        .unwrap(),
        (12, 8000, 77, 33, "subagent".into())
    );
    c.execute("UPDATE usage SET purpose='cache_keepalive'", []).unwrap();
    assert!(c.execute("UPDATE usage SET purpose='garbage'", []).is_err());
}
