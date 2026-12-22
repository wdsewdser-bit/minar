use harness_store::{
    apply_migrations, apply_migrations_with, part_compaction as parts, queries, MIGRATIONS,
};
use rusqlite::{Connection, Transaction};
use serde_json::json;

fn append(c: &Connection, seq: u64, kind: &str, run: &str, text: &str) -> u64 {
    c.execute(
        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
        VALUES (?1,'s',?2,?3,1,?2,?4,?5)",
        (
            format!("event-{seq}"),
            seq,
            kind,
            run,
            json!({"message_id":run,"text":text}).to_string(),
        ),
    )
    .unwrap();
    c.execute("UPDATE stream SET last_seq=?1 WHERE id='s'", [seq])
        .unwrap();
    c.last_insert_rowid() as u64
}

fn compact(tx: &Transaction<'_>, run: &str) -> usize {
    parts::compact_run(tx, "s", run).unwrap()
}

#[test]
fn migration_watermark_does_not_sweep_old_or_straddling_turns() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..12]).unwrap();
    c.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])
        .unwrap();
    let start = append(&c, 1, "run.started", "old", "");
    append(&c, 2, "message.part", "old", "旧");
    apply_migrations(&mut c).unwrap();
    assert_eq!(
        c.query_row(
            "SELECT value_json FROM meta WHERE key='part_compaction_start'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        (start + 1).to_string()
    );
    let tx = c.transaction().unwrap();
    append(&tx, 3, "message.part", "old", "🙂");
    parts::mark_pending(&tx, "s", "old").unwrap();
    append(&tx, 4, "run.finished", "old", "");
    assert!(parts::pending_runs(&tx).unwrap().is_empty());
    assert_eq!(parts::compact_pending(&tx, "s", "old", 0).unwrap(), None);
    assert_eq!(
        parts::historical_runs(&tx).unwrap(),
        vec![("s".into(), "old".into())]
    );
    assert_eq!(compact(&tx, "old"), 1);
    assert_eq!(compact(&tx, "old"), 0);
}

#[test]
fn utf8_limit_reference_barrier_and_logical_event_ranges() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])
        .unwrap();
    append(&c, 1, "run.started", "run", "");
    append(&c, 2, "message.part", "run", &"x".repeat(32761));
    let g3 = append(&c, 3, "message.part", "run", "中🙂");
    append(&c, 4, "message.part", "run", "！");
    append(&c, 5, "message.part", "run", "🐈");
    append(&c, 6, "message.part", "run", "尾");
    append(&c, 7, "message.part", "run", "页");
    append(&c, 8, "run.finished", "run", "");
    c.execute("INSERT INTO blob(hash,rev_short,byte_len,media_type,storage,inline_data,created_at_ms) VALUES('test','test',0,'x','inline',x'',0)",[]).unwrap();
    c.execute("INSERT INTO event_blob VALUES('event-5','test','test')", [])
        .unwrap();
    c.execute(
        "INSERT INTO meta(key,value_json) VALUES('context_ack:logical:s', '6')",
        [],
    )
    .unwrap();
    let before = queries::list_events(&c, "s", 0, 100).unwrap();
    let tx = c.transaction().unwrap();
    assert_eq!(compact(&tx, "run"), 2);
    assert_eq!(compact(&tx, "run"), 0);
    assert_eq!(tx.query_row("SELECT length(CAST(json_extract(payload_json,'$.text') AS BLOB)) FROM event WHERE gseq=?1",[g3],|r|r.get::<_,usize>(0)).unwrap(),32768);
    assert_eq!(
        tx.query_row(
            "SELECT count(*) FROM event WHERE event_id IN('event-5','event-6')",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        2
    );
    for a in 0..=8 {
        assert_eq!(parts::gseq_at_seq(&tx, "s", a).unwrap(), a);
        assert_eq!(
            parts::session_seqs(&tx, "s", a)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            (1..=a).collect::<Vec<_>>()
        );
        // 回放缓存整条流的序号再按 through 截取，必须与直接按 through 读出的集合相同。
        // Replay caches the whole stream's seqs and cuts at `through`; that must equal a direct read.
        assert_eq!(
            parts::session_seqs(&tx, "s", u64::MAX)
                .unwrap()
                .range(..=a)
                .copied()
                .collect::<Vec<_>>(),
            (1..=a).collect::<Vec<_>>()
        );
        for b in a..=8 {
            for limit in [1, 2, 100] {
                let expected: Vec<_> = before
                    .iter()
                    .filter(|e| e.seq > a && e.seq <= b)
                    .take(limit as usize)
                    .cloned()
                    .collect();
                let bounds = parts::EventBounds {
                    after_seq: a,
                    through_seq: Some(b),
                    ..Default::default()
                };
                assert_eq!(
                    queries::list_event_range(&tx, "s", bounds, limit, true).unwrap(),
                    expected
                );
                let bounds = parts::EventBounds {
                    after_gseq: a,
                    through_gseq: Some(b),
                    ..Default::default()
                };
                assert_eq!(
                    queries::list_event_range(&tx, "s", bounds, limit, true).unwrap(),
                    expected
                );
            }
        }
    }
    assert_eq!(queries::list_events(&tx, "s", 0, 100).unwrap(), before);
    tx.commit().unwrap();
}

#[test]
fn folding_page_by_page_ends_with_the_same_rows_as_one_pass() {
    let fixture = || {
        let mut c = Connection::open_in_memory().unwrap();
        apply_migrations(&mut c).unwrap();
        c.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])
            .unwrap();
        append(&c, 1, "run.started", "run", "");
        for seq in 2..=6000 {
            // Tool calls end some groups early; the stretch after 2800 fills whole pages.
            let tool = seq < 2800 && seq % 700 == 0;
            append(&c, seq, if tool { "tool.state" } else { "message.part" }, "run", "字");
        }
        append(&c, 6001, "run.finished", "run", "");
        c.execute("INSERT INTO meta(key,value_json) VALUES('context_ack:logical:s','1500')", [])
            .unwrap();
        c
    };
    let rows = |c: &Connection| -> Vec<(u64, String, Option<Vec<u8>>)> {
        c.prepare("SELECT gseq,payload_json,part_boundaries FROM event ORDER BY gseq")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let mut once = fixture();
    let tx = once.transaction().unwrap();
    assert!(compact(&tx, "run") > 5900);
    tx.commit().unwrap();

    let mut paged = fixture();
    let tx = paged.transaction().unwrap();
    parts::mark_pending(&tx, "s", "run").unwrap();
    tx.commit().unwrap();
    let (mut after, mut pages) = (Some(0), 0);
    while let Some(from) = after {
        assert_eq!(parts::pending_runs(&paged).unwrap().len(), 1);
        let before = rows(&paged).len();
        let tx = paged.transaction().unwrap();
        after = parts::compact_pending(&tx, "s", "run", from).unwrap();
        tx.commit().unwrap();
        assert!(before - rows(&paged).len() < 1024);
        pages += 1;
        if pages == 3 {
            after = Some(0); // A restart in the middle starts over.
        }
    }
    assert!(pages > 6);
    assert_eq!(rows(&paged), rows(&once));
    assert!(parts::pending_runs(&paged).unwrap().is_empty());
}

#[test]
fn compaction_does_not_create_a_row_larger_than_the_replay_budget() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])
        .unwrap();
    append(&c, 1, "run.started", "run", "");
    let escaped = "\0".repeat(16 * 1024);
    append(&c, 2, "message.part", "run", &escaped);
    append(&c, 3, "message.part", "run", &escaped);
    append(&c, 4, "run.finished", "run", "");
    let tx = c.transaction().unwrap();
    assert_eq!(compact(&tx, "run"), 0);
}

#[test]
#[ignore = "timing comparison on a large temporary SQLite fixture"]
fn compaction_large_history_benchmark() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("fixture.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute_batch("INSERT INTO stream(id,kind) VALUES('s','session');
        INSERT INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms) VALUES('d','d','test','d','[]',0);
        WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<60000)
        INSERT INTO command_dedupe SELECT 'd', printf('past-%d',n),'test','h','{}',n+100000,0 FROM numbers;")
        .unwrap_or_else(|e| panic!("seed fixture: {e}"));
    let tx = c.transaction().unwrap();
    append(&tx, 1, "run.started", "large", "");
    for seq in 2..=4097 {
        append(&tx, seq, "message.part", "large", "中文🙂");
    }
    append(&tx, 4098, "run.finished", "large", "");
    tx.execute(
        "INSERT INTO command_dedupe VALUES('d','protect','test','h','{}',10,0)",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
    let started = std::time::Instant::now();
    let tx = c.transaction().unwrap();
    let removed = compact(&tx, "large");
    tx.commit().unwrap();
    let elapsed = started.elapsed();
    assert!(removed > 4000);
    assert!(c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE gseq=10)",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    println!(
        "compaction {} ms: 4096 parts, 60001 command_dedupe rows, removed {removed}",
        elapsed.as_millis()
    );
}

#[test]
fn cut_lookup_cannot_lose_a_row_while_another_connection_expands_the_group() {
    use rusqlite::ffi;
    use std::ffi::c_void;
    struct Interleave<'a> {
        writer: &'a Connection,
        statements: usize,
        expanded: bool,
    }
    // On a split read, force the writer commit after the first SELECT and
    // before the second. The callback borrows a different WAL connection;
    // no panic is allowed across SQLite's FFI boundary.
    unsafe extern "C" fn trace(_: u32, state: *mut c_void, _: *mut c_void, _: *mut c_void) -> i32 {
        let state = unsafe { &mut *state.cast::<Interleave<'_>>() };
        state.statements += 1;
        if state.statements == 2 {
            state.expanded = state
                .writer
                .execute_batch(
                    "BEGIN; INSERT OR REPLACE INTO event SELECT * FROM original; COMMIT;",
                )
                .is_ok();
        }
        0
    }
    fn traced(
        reader: &Connection,
        writer: &Connection,
        lookup: impl FnOnce(&Connection) -> u64,
    ) -> (u64, usize, bool) {
        let mut state = Interleave {
            writer,
            statements: 0,
            expanded: false,
        };
        let db = unsafe { reader.handle() };
        assert_eq!(
            unsafe {
                ffi::sqlite3_trace_v2(
                    db,
                    ffi::SQLITE_TRACE_STMT as u32,
                    Some(trace),
                    (&mut state as *mut Interleave<'_>).cast(),
                )
            },
            ffi::SQLITE_OK
        );
        // Unregister even if the queried result is an error; lookup records a
        // sentinel rather than panicking while the callback is installed.
        let value = lookup(reader);
        unsafe {
            ffi::sqlite3_trace_v2(db, 0, None, std::ptr::null_mut());
        }
        (value, state.statements, state.expanded)
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.sqlite");
    let mut writer = Connection::open(&path).unwrap();
    apply_migrations(&mut writer).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL; INSERT INTO stream(id,kind) VALUES('s','session');",
        )
        .unwrap();
    for (seq, kind, text) in [
        (1, "run.started", ""),
        (2, "message.part", "A"),
        (3, "message.part", "中🙂"),
        (4, "message.part", "B"),
        (5, "run.finished", ""),
    ] {
        append(&writer, seq, kind, "r", text);
    }
    writer
        .execute_batch(
            "CREATE TEMP TABLE original AS SELECT * FROM event WHERE seq BETWEEN 2 AND 4",
        )
        .unwrap();
    let pack = |writer: &mut Connection| {
        let tx = writer.transaction().unwrap();
        assert_eq!(compact(&tx, "r"), 2);
        tx.commit().unwrap();
    };
    pack(&mut writer);
    let reader = Connection::open(&path).unwrap();
    // Validate the interleaving by replaying the old header/body/fallback sequence.
    let old = traced(&reader, &writer, |c| -> u64 {
        let run = || -> rusqlite::Result<u64> {
            let owner: u64 = c.query_row(
                "SELECT gseq FROM event WHERE stream_id='s' AND seq>=3 ORDER BY seq LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            let packed: bool = c.query_row(
                "SELECT part_boundaries IS NOT NULL FROM event WHERE gseq=?1",
                [owner],
                |r| r.get(0),
            )?;
            if packed {
                return Ok(3);
            }
            c.query_row(
                "SELECT gseq FROM event WHERE stream_id='s' AND seq<3 ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
        };
        run().unwrap_or(0)
    });
    assert_eq!(old, (2, 3, true));
    pack(&mut writer);
    assert_eq!(
        traced(&reader, &writer, |c| parts::gseq_at_seq(c, "s", 3)
            .unwrap_or(0)),
        (3, 1, false)
    );
}

#[test]
fn a_one_event_page_does_not_construct_the_packed_suffix() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])
        .unwrap();
    append(&c, 1, "run.started", "r", "");
    append(&c, 2, "message.part", "r", "a");
    append(&c, 3, "message.part", "r", "中");
    append(&c, 4, "message.part", "r", "b");
    append(&c, 5, "run.finished", "r", "");
    let tx = c.transaction().unwrap();
    assert_eq!(compact(&tx, "r"), 2);
    tx.commit().unwrap();
    let mut meta: Vec<u8> = c
        .query_row("SELECT part_boundaries FROM event WHERE seq=4", [], |r| {
            r.get(0)
        })
        .unwrap();
    // Move the second UTF-8 boundary into the middle of 中; the first is valid.
    assert_eq!((meta[12], meta[22]), (3, 1));
    meta[12] = 1;
    meta[22] = 3;
    c.execute("UPDATE event SET part_boundaries=?1 WHERE seq=4", [meta])
        .unwrap();
    assert_eq!(
        queries::list_events(&c, "s", 1, 1).unwrap()[0].payload_json["text"],
        "a"
    );
    assert!(queries::list_events(&c, "s", 2, 1).is_err());
}

#[test]
fn reference_checks_seek_the_large_tables_by_event_pointer() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    for (table, column, index) in [
        ("command_dedupe", "accepted_gseq", "part_ref_command"),
        ("file_change", "prepared_gseq", "part_ref_file_prepared"),
        ("file_change", "completed_gseq", "part_ref_file_completed"),
        ("file_change", "attributed_gseq", "part_ref_file_attributed"),
    ] {
        let detail: String = c
            .query_row(
                &format!("EXPLAIN QUERY PLAN SELECT 1 FROM {table} WHERE {column}=?1"),
                [10],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            detail.contains("SEARCH") && detail.contains(index),
            "{detail}"
        );
    }
}
