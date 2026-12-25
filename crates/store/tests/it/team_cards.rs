use harness_store::{
    apply_migrations,
    job_notifications::{settle_background_subagent_in_tx, BackgroundSubagentJob},
    team::{self, TeamCardSpec, TeamKind, TeamNeed},
};
use rusqlite::Connection;
use serde_json::{json, Value};

fn db() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute(
        "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','synthetic','synthetic',0)",
        [],
    )
    .unwrap();
    session(&c, "owner", None);
    c
}

fn session(c: &Connection, id: &str, parent: Option<&str>) {
    c.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)", [id]).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
        VALUES (?1,'ws',?2,'fixture','fixture','fixture','{}','{}',json_object('subagent_name','label-'||?1),'idle',0,0)",
        (id,parent)).unwrap();
}

// The production insert_child_session calls this job insert inside its own writer transaction.
fn job(c: &mut Connection, run: &str, child: &str, need: Option<(&str, &str)>) -> BackgroundSubagentJob {
    let tx = c.transaction().unwrap();
    session(&tx, child, Some("owner"));
    let j = spec(run, child, need);
    j.insert(&tx, 0).unwrap();
    tx.commit().unwrap();
    j
}
fn spec(run: &str, child: &str, need: Option<(&str, &str)>) -> BackgroundSubagentJob {
    BackgroundSubagentJob {
        id: format!("job-{child}"),
        parent: "owner".into(),
        child: child.into(),
        call: format!("call-{child}"),
        origin_run: run.into(),
        team: Some(TeamCardSpec {
            acceptance: None,
            task: format!("Task {child}"),
            needs: need.map(|(producer, key)| TeamNeed {
                producer: producer.into(),
                key: key.into(),
                paths: Vec::new(),
            }),
        }),
    }
}
fn publish(c: &mut Connection, producer: &str, key: Option<&str>, text: &str, e: Option<i64>) -> Value {
    let tx = c.transaction().unwrap();
    let fact = team::post_fact(&tx, producer, key, text, e).unwrap();
    tx.commit().unwrap();
    fact
}

#[test]
fn admission_and_job_are_atomic_and_non_team_jobs_do_not_get_cards() {
    let mut c = db();
    job(&mut c, "run-1", "p", None);
    let tx = c.transaction().unwrap();
    session(&tx, "bad", Some("owner"));
    let j = spec("run-2", "bad", Some(("label-p", "schema")));
    assert!(j.insert(&tx, 0).is_err(), "producer belongs to an older team");
    drop(tx);
    for table in ["job", "session", "team_card"] {
        let n: i64 = c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
        assert_eq!(n, if table == "session" { 2 } else { 1 }, "{table}");
    }
    let tx = c.transaction().unwrap();
    session(&tx, "plain", Some("owner"));
    let mut j = spec("run-1", "plain", None);
    j.team = None;
    j.insert(&tx, 0).unwrap();
    tx.commit().unwrap();
    assert!(team::team_for_child(&c, "plain").unwrap().is_none());
}

#[test]
fn only_named_recipient_gets_offer_and_reading_does_not_acknowledge() {
    let mut c = db();
    job(&mut c, "run-1", "p", None);
    job(&mut c, "run-1", "consumer", Some(("label-p", "schema")));
    job(&mut c, "run-1", "unrelated", None);
    let first = publish(&mut c, "p", None, "synthetic change", None);
    assert_eq!(first["route"], "contract");
    assert_eq!(first["key"], "schema");
    assert_eq!(first["evidence"], "no evidence attached");
    let wrong = publish(&mut c, "p", Some("schemas"), "misspelled", None);
    assert_eq!(wrong["route"], "direct_owner");
    let v = team::read_board(&c, "run-1", "unrelated").unwrap();
    assert_eq!(v["facts"], json!([]));
    assert!(team::offer(&c, "unrelated").unwrap().is_none());
    let offered = team::offer(&c, "consumer").unwrap().unwrap();
    assert!(offered.text.contains("synthetic change") && offered.text.contains("no evidence attached"));
    assert!(!offered.text.contains("misspelled"));
    assert_eq!(team::offer(&c, "consumer").unwrap().unwrap(), offered);
    let v = team::read_root(&c, "owner", "run-1").unwrap();
    assert_eq!(v["facts"][0]["sent_recipients"], 0);
    let tx = c.transaction().unwrap();
    team::advance(&tx, "consumer", offered.through).unwrap();
    tx.commit().unwrap();
    assert!(team::offer(&c, "consumer").unwrap().is_none());
    let v = team::read_root(&c, "owner", "run-1").unwrap();
    assert_eq!(v["facts"][0]["sent_recipients"], 1);
}

#[test]
fn ambiguous_or_missing_key_reaches_owner_once_without_an_extra_wake() {
    let mut c = db();
    let j = job(&mut c, "old-run", "p", None);
    job(&mut c, "old-run", "c1", Some(("p", "red")));
    job(&mut c, "old-run", "c2", Some(("p", "blue")));
    assert_eq!(team::read_board(&c, "old-run", "p").unwrap()["publishes"], json!(["blue", "red"]));
    let f = publish(&mut c, "p", None, "ambiguous", None);
    assert_eq!(f["route"], "direct_owner");
    assert!(f["key"].is_null());
    assert!(team::offer(&c, "c1").unwrap().is_none());
    let after_wake = team::read_root(&c, "owner", "notice-turn").unwrap();
    assert_eq!(after_wake["facts"][0]["text"], "ambiguous");
    assert_eq!(after_wake["active"], false);
    // Returning from a later root run cannot hide the actual fallback content in the older notice.
    job(&mut c, "new-run", "new", None);
    assert_eq!(team::read_root(&c, "owner", "new-run").unwrap()["facts"], json!([]));
    let tx = c.transaction().unwrap();
    assert!(settle_background_subagent_in_tx(
        &tx,
        &j,
        "succeeded",
        json!({"call_id":"fixture"}),
        json!({"summary":"done","output":"report"}),
        2
    )
    .unwrap());
    tx.commit().unwrap();
    let (n, raw): (i64, String) =
        c.query_row("SELECT COUNT(*),payload FROM job_notification", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(n, 1);
    let receipt: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        receipt["summary"].as_str().unwrap().contains("direct")
            || receipt["summary"].as_str().unwrap().contains("routed to you")
    );
    assert!(receipt["output"].as_str().unwrap().contains("ambiguous"));
}

#[test]
fn prior_unmatched_fact_stays_owner_only_and_ordered_pages_are_not_lost() {
    let mut c = db();
    job(&mut c, "a", "p", None);
    let f = publish(&mut c, "p", Some("schema"), "already published", None);
    assert_eq!(f["route"], "direct_owner");
    job(&mut c, "a", "c", Some(("p", "schema")));
    // The handle has been resolved against an actual source event before passing it to the store.
    c.execute(
        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
          VALUES ('synthetic-result','p',7,'tool.state',1,0,'{}')",
        [],
    )
    .unwrap();
    for i in 1..10 {
        publish(&mut c, "p", Some("schema"), &format!("item-{i}"), Some(7));
    }
    let first = team::offer(&c, "c").unwrap().unwrap();
    let rollover = team::offer_window(&c, "c").unwrap().unwrap();
    assert_eq!(rollover.through, 10);
    assert!(rollover.text.contains("item-1") && rollover.text.contains("item-9"));
    assert_eq!(first.through, 9);
    assert!(!first.text.contains("already published"));
    let tx = c.transaction().unwrap();
    team::advance(&tx, "c", first.through).unwrap();
    tx.commit().unwrap();
    let second = team::offer(&c, "c").unwrap().unwrap();
    assert_eq!(second.through, 10);
    assert!(second.text.contains("item-9"));
    assert!(!second.text.contains("already published"));
    let v = team::read_root(&c, "owner", "a").unwrap();
    assert_eq!(v["facts"][1]["evidence"], team::evidence_handle("p", 7));
    assert_ne!(v["facts"][1]["evidence"], team::evidence_handle("c", 7));
    assert!(first.text.contains(&team::evidence_handle("p", 7)));
    assert_eq!(v["facts"][0]["matching_recipients"], 0);
    assert_eq!(v["facts"][0]["sent_recipients"], 0);
    assert_eq!(team::read_board(&c, "a", "c").unwrap()["facts"].as_array().unwrap().len(), 9);
}

/// For a model that gets updates with several results before it is known whether it has read the first.
#[test]
fn a_recipient_gets_the_next_page_before_it_has_confirmed_the_last() {
    let mut c = db();
    job(&mut c, "a", "p", None);
    job(&mut c, "a", "c", Some(("p", "schema")));
    for i in 1..10 {
        publish(&mut c, "p", Some("schema"), &format!("item-{i}"), None);
    }
    let first = team::offer(&c, "c").unwrap().unwrap();
    assert_eq!(team::offer_after(&c, "c", 0).unwrap().unwrap(), first);
    let second = team::offer_after(&c, "c", first.through).unwrap().unwrap();
    assert!(second.text.contains("item-9") && !second.text.contains("item-8"), "{}", second.text);
    assert!(team::offer_after(&c, "c", second.through).unwrap().is_none());
    assert_eq!(team::offer(&c, "c").unwrap().unwrap(), first, "to hand out is not to confirm");
    let tx = c.transaction().unwrap();
    team::advance(&tx, "c", second.through).unwrap();
    tx.commit().unwrap();
    assert!(team::offer_after(&c, "c", first.through).unwrap().is_none(), "what was read does not come back");
}

#[test]
fn lone_finished_consumer_does_not_swallow_late_publications() {
    let mut c = db();
    job(&mut c, "a", "p", None);
    let consumer = job(&mut c, "a", "c", Some(("p", "red")));
    let tx = c.transaction().unwrap();
    settle_background_subagent_in_tx(&tx, &consumer, "succeeded", json!({"call_id":"done"}), json!({}), 0).unwrap();
    tx.commit().unwrap();
    assert_eq!(team::read_board(&c, "a", "p").unwrap()["publishes"], json!([]));
    assert_eq!(publish(&mut c, "p", Some("red"), "late", None)["route"], "direct_owner");
    assert!(team::offer(&c, "c").unwrap().is_none());
    let row = team::read_root(&c, "owner", "a").unwrap();
    assert_eq!(row["facts"][0]["matching_recipients"], 0);
    assert_eq!(row["active"], true);
}

fn checked(c: &mut Connection, child: &str) -> BackgroundSubagentJob {
    use team::TeamAcceptance;
    let tx = c.transaction().unwrap();
    session(&tx, child, Some("owner"));
    let mut j = spec("board", child, None);
    j.team.as_mut().unwrap().acceptance =
        Some(TeamAcceptance::NamedTest { command: "test fixture".into(), cwd: "src".into(), exact_pytest: None });
    j.insert(&tx, 0).unwrap();
    tx.commit().unwrap();
    j
}

#[test]
fn strict_card_candidate_is_provisional_and_consumed_with_its_terminal_job() {
    let mut c = db();
    let mut j = spec("board", "strict", None);
    j.team.as_mut().unwrap().acceptance = Some(team::TeamAcceptance::NamedTest {
        command: "pytest exact".into(),
        cwd: ".".into(),
        exact_pytest: Some(team::ExactPytest {
            targets: vec!["test_owner.py::test_example".into()],
            proof_paths: vec!["impl.py".into()],
            frozen_fixtures: vec![("test_owner.py".into(), "private fixture stamp".into())],
        }),
    });
    let tx = c.transaction().unwrap();
    session(&tx, &j.child, Some("owner"));
    j.insert(&tx, 0).unwrap();
    assert!(team::begin_check(&tx, &j.child, &j.id, "pytest exact", ".").unwrap().is_none());
    let ticket = team::begin_exact_check(&tx, &j.child, &j.id).unwrap().unwrap();
    team::save_exact_candidate(&tx, &ticket, "host-receipt").unwrap();
    tx.commit().unwrap();
    assert!(!team::has_green_check(&c, &j.child, &j.id).unwrap());
    let board = team::read_board(&c, "board", "owner").unwrap();
    assert_eq!(board["cards"][0]["acceptance"]["exact_pytest"]["targets"][0], "test_owner.py::test_example");
    assert!(!board.to_string().contains("private fixture stamp"));
    assert_eq!(team::exact_candidate(&c, &j.child, &j.id).unwrap().unwrap().1, "host-receipt");

    let tx = c.transaction().unwrap();
    team::finish_check(&tx, &ticket, Some(0)).unwrap();
    assert!(settle_background_subagent_in_tx(&tx, &j, "succeeded", json!({"call_id":j.call}), json!({}), 10).unwrap());
    tx.commit().unwrap();
    assert_eq!(state(&c, &j.child), "accepted");
    assert!(team::exact_candidate(&c, &j.child, &j.id).unwrap().is_none());
    let metadata: i64 =
        c.query_row("SELECT count(*) FROM meta WHERE key LIKE 'team_exact_check:%'", [], |r| r.get(0)).unwrap();
    assert_eq!(metadata, 0);
}
fn settle(c: &mut Connection, j: &BackgroundSubagentJob, state: &str) {
    let tx = c.transaction().unwrap();
    let payload = json!({"status":state,"output":"report"});
    let _ = settle_background_subagent_in_tx(&tx, j, state, json!({"call_id":j.call}), payload, 10).unwrap();
    tx.commit().unwrap();
}
/// What the owner was told, oldest first.
fn notices(c: &Connection) -> Vec<String> {
    let mut stmt = c.prepare("SELECT payload FROM job_notification WHERE session_id='owner' ORDER BY rowid").unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}
fn state(c: &Connection, child: &str) -> String {
    c.query_row("SELECT card_state FROM team_cards WHERE child=?1", [child], |r| r.get(0)).unwrap()
}
fn resume(c: &mut Connection, j: &BackgroundSubagentJob, id: &str) -> BackgroundSubagentJob {
    let mut next = j.clone();
    next.id = id.into();
    next.call = format!("call-{id}");
    next.team = None;
    next.origin_run = "later-owner-turn".into();
    let tx = c.transaction().unwrap();
    next.insert(&tx, 5).unwrap();
    tx.commit().unwrap();
    next
}
fn start(c: &mut Connection, j: &BackgroundSubagentJob) -> team::CheckTicket {
    let tx = c.transaction().unwrap();
    let t = team::begin_check(&tx, &j.child, &j.id, "test fixture", "src").unwrap().unwrap();
    tx.commit().unwrap();
    t
}
fn end(c: &mut Connection, t: &team::CheckTicket, code: Option<i32>) {
    let tx = c.transaction().unwrap();
    team::finish_check(&tx, t, code).unwrap();
    tx.commit().unwrap();
}
fn event(c: &Connection, child: &str, kind: &str, body: Value) -> i64 {
    let seq: i64 = c
        .query_row("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq", [child], |r| r.get(0))
        .unwrap();
    c.execute(
        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,?2,?3,?4,1,1,?5)",
        (format!("fixture-{child}-{seq}"), child, seq, kind, body.to_string()),
    )
    .unwrap();
    seq
}
fn artifact(c: &mut Connection, j: &BackgroundSubagentJob) -> i64 {
    let seq = event(
        c,
        &j.child,
        "tool.state",
        json!({"state":"completed","name":"read","meta":{"path":"notes.txt"},"output":"actual fixture body"}),
    );
    let tx = c.transaction().unwrap();
    team::register_read(&tx, &j.child, &j.id, seq).unwrap();
    tx.commit().unwrap();
    seq
}

#[test]
fn latest_exact_check_after_current_attempt_writes_only_and_settlement_is_not_approval() {
    let mut c = db();
    let j = checked(&mut c, "a");
    let tx = c.transaction().unwrap();
    for (cmd, cwd) in [("TEST fixture", "src"), ("test fixture", ".")] {
        assert!(team::begin_check(&tx, "a", &j.id, cmd, cwd).unwrap().is_none());
    }
    tx.commit().unwrap();
    let t = start(&mut c, &j);
    let tx = c.transaction().unwrap();
    team::record_write(&tx, "a", &j.id).unwrap();
    tx.commit().unwrap();
    event(&c, "a", "file.change", json!({"phase":"applied"}));
    end(&mut c, &t, Some(0)); // Out-of-order exit after a write: not a check of those bytes.
    assert!(!team::has_green_check(&c, "a", &j.id).unwrap());
    let older = start(&mut c, &j);
    let newer = start(&mut c, &j);
    end(&mut c, &newer, Some(2));
    end(&mut c, &older, Some(0));
    assert!(!team::has_green_check(&c, "a", &j.id).unwrap());
    settle(&mut c, &j, "succeeded");
    assert_eq!(state(&c, "a"), "needs_work");
    let j2 = resume(&mut c, &j, "new");
    assert_eq!(state(&c, "a"), "running");
    end(&mut c, &newer, Some(0));
    settle(&mut c, &j, "failed");
    assert_eq!(team::team_for_child(&c, "a").unwrap().as_deref(), Some("board"));
    assert!(!team::has_green_check(&c, "a", &j2.id).unwrap());
    let retry = start(&mut c, &j2);
    end(&mut c, &retry, Some(0));
    assert_eq!(state(&c, "a"), "running");
    settle(&mut c, &j2, "succeeded");
    assert_eq!(state(&c, "a"), "accepted");
    let later = resume(&mut c, &j2, "unrelated");
    assert_ne!(later.id, j2.id);
    let tx = c.transaction().unwrap();
    team::record_write(&tx, "a", &later.id).unwrap();
    tx.commit().unwrap();
    event(&c, "a", "file.change", json!({"phase":"applied"}));
    assert_eq!(state(&c, "a"), "accepted");
}

#[test]
fn late_terminal_result_of_old_attempt_does_not_move_resumed_card() {
    let mut c = db();
    let a = job(&mut c, "board", "a", None);
    let b = resume(&mut c, &a, "newer");
    settle(&mut c, &a, "succeeded");
    assert_eq!(state(&c, "a"), "running");
    settle(&mut c, &b, "failed");
    assert_eq!(state(&c, "a"), "needs_work");
}

#[test]
fn judgment_requires_direct_owner_current_read_and_missing_gap_reminds_once() {
    let mut c = db();
    let old = job(&mut c, "board", "runner", None);
    let n = artifact(&mut c, &old);
    let old_handle = team::evidence_handle("runner", n);
    settle(&mut c, &old, "failed");
    let j = resume(&mut c, &old, "new-job");
    let n = artifact(&mut c, &j);
    let current = team::evidence_handle("runner", n);
    publish(&mut c, "runner", None, "The fixture is readable", Some(n));
    settle(&mut c, &j, "succeeded");
    assert_eq!(state(&c, "runner"), "ready_to_verify");
    let tx = c.transaction().unwrap();
    assert_eq!(team::read_artifact(&tx, "owner", "runner", &current).unwrap()["output"], "actual fixture body");
    assert!(team::read_artifact(&tx, "owner", "runner", &old_handle).is_err());
    assert!(team::read_artifact(&tx, "unrelated", "runner", &current).is_err());
    assert!(team::accept(&tx, "runner", "runner", &current).is_err());
    assert!(team::accept(&tx, "unrelated", "runner", &current).is_err());
    let first = team::accept(&tx, "owner", "runner", "").unwrap();
    assert_eq!(first["accepted"], false);
    assert!(first["reminder"].is_string());
    let again = team::accept(&tx, "owner", "runner", &old_handle).unwrap();
    assert_eq!(again["accepted"], false);
    assert!(again["reminder"].is_null());
    assert_eq!(team::accept(&tx, "owner", "runner", &current).unwrap()["accepted"], true);
    tx.commit().unwrap();
    assert_eq!(state(&c, "runner"), "accepted");
    assert_eq!(team::read_root(&c, "owner", "board").unwrap()["cards"][0]["artifacts"], json!([current]));
}

#[test]
fn question_and_decision_share_fact_cursor_for_the_exact_named_recipients() {
    let mut c = db();
    job(&mut c, "board", "writer", None);
    job(&mut c, "board", "reader", Some(("writer", "schema")));
    job(&mut c, "board", "other", None);
    publish(&mut c, "writer", None, "facts before questions", None);
    let tx = c.transaction().unwrap();
    let q = team::ask(&tx, "reader", "reader", "owner", "Use v2?").unwrap()["id"].as_i64().unwrap();
    assert!(team::decide(&tx, "other", q, "v1").is_err());
    assert!(team::ask(&tx, "other", "reader", "owner", "not my card").is_err());
    tx.commit().unwrap();
    let owner_offer = team::offer(&c, "owner").unwrap().unwrap();
    assert!(owner_offer.text.contains("Use v2?"));
    let tx = c.transaction().unwrap();
    team::advance(&tx, "owner", owner_offer.through).unwrap();
    team::decide(&tx, "owner", q, "yes, use v2").unwrap();
    assert!(team::decide(&tx, "owner", q, "no").is_err());
    tx.commit().unwrap();
    assert!(team::offer(&c, "owner").unwrap().is_none());
    let reader = team::offer(&c, "reader").unwrap().unwrap();
    assert!(reader.text.contains("facts before questions") && reader.text.contains("yes, use v2"));
    assert!(!reader.text.contains("Use v2?"));
    assert!(team::offer(&c, "other").unwrap().is_none());
    let tx = c.transaction().unwrap();
    team::advance(&tx, "reader", reader.through).unwrap();
    tx.commit().unwrap();
    assert!(team::offer(&c, "reader").unwrap().is_none());
    let b = team::read_board(&c, "board", "reader").unwrap();
    assert_eq!(b["cards"][1]["open_questions"], json!([]));
    assert_eq!(b["cards"][1]["questions"][0]["decision"], "yes, use v2");
}

#[test]
fn unfinished_contract_gap_and_acceptance_gap_do_not_repeat_across_resumes() {
    let mut c = db();
    let p = checked(&mut c, "writer");
    job(&mut c, "board", "waiting", Some(("writer", "interface")));
    publish(&mut c, "writer", Some("interface"), "No artifact handle yet", None);
    settle(&mut c, &p, "succeeded");
    let next = resume(&mut c, &p, "fresh-attempt");
    settle(&mut c, &next, "succeeded");
    let notices = notices(&c);
    assert!(notices[0].contains("interface") && notices[0].contains("test fixture"));
    assert!(!notices[1].contains("interface") && !notices[1].contains("test fixture"));
}

#[test]
fn a_question_leaves_the_card_open_and_the_reminders_for_the_end_of_the_work() {
    let mut c = db();
    let asks = checked(&mut c, "writer");
    job(&mut c, "board", "reader", Some(("writer", "interface")));
    let card = |c: &Connection| {
        let board = team::read_board(c, "board", "owner").unwrap();
        let cards = board["cards"].as_array().unwrap();
        cards.iter().find(|card| card["child"] == "writer").unwrap()["card_state"].clone()
    };
    settle(&mut c, &asks, "waiting");
    assert_eq!(card(&c), "waiting");
    let answered = resume(&mut c, &asks, "answered");
    assert_eq!(card(&c), "running");
    settle(&mut c, &answered, "succeeded");
    assert_eq!(card(&c), "needs_work");
    let notices = notices(&c);
    assert!(!notices[0].contains("interface") && !notices[0].contains("test fixture"), "{}", notices[0]);
    assert!(notices[1].contains("interface") && notices[1].contains("test fixture"), "{}", notices[1]);
}

#[test]
fn migration_keeps_version_21_boards_reports_and_cursor() {
    use harness_store::{apply_migrations_with, MIGRATIONS};
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..21]).unwrap();
    c.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','test','test',0);")
        .unwrap();
    session(&c, "owner", None);
    session(&c, "legacy", Some("owner"));
    c.execute_batch(
        "INSERT INTO job(id,session_id,kind,state,spec_json,created_at_ms,updated_at_ms)
         VALUES ('old','owner','subagent','succeeded','{\"origin_run_id\":\"old-board\"}',0,0);
         INSERT INTO team_card(child,job_id,task,through_seq) VALUES ('legacy','old','fixture',13);
         INSERT INTO team_fact(producer,body,owner_fallback) VALUES ('legacy','fixture fact',1);",
    )
    .unwrap();
    apply_migrations(&mut c).unwrap();
    let b = team::read_root(&c, "owner", "old-board").unwrap();
    assert_eq!(b["active"], true);
    assert_eq!(team::kind_for_card(&c, "legacy").unwrap(), Some(TeamKind::OneShot));
    assert_eq!(b["cards"][0]["card_state"], "ready_to_verify");
    assert_eq!(b["facts"][0]["text"], "fixture fact");
    assert_eq!(c.query_row("SELECT through_seq FROM team_card", [], |r| r.get::<_, i64>(0)).unwrap(), 13);
}

#[test]
fn terminal_attempt_cannot_gain_a_late_green_or_an_artifact_from_a_stale_reader() {
    let mut c = db();
    let j = checked(&mut c, "c");
    let ticket = start(&mut c, &j);
    settle(&mut c, &j, "succeeded");
    end(&mut c, &ticket, Some(0));
    assert_eq!(state(&c, "c"), "needs_work");
    let _next = resume(&mut c, &j, "retry");
    let seq = event(&c, "c", "tool.state", json!({"name":"read","state":"completed"}));
    let tx = c.transaction().unwrap();
    assert!(!team::register_read(&tx, "c", &j.id, seq).unwrap());
    tx.commit().unwrap();
}

#[test]
fn nested_cards_keep_original_board_direct_owner_and_kind_on_resume() {
    let mut c = db();
    let insert = |c: &mut Connection, parent: &str, child: &str, run: &str, kind, producer: Option<&str>| {
        let mut j = spec(run, child, producer.map(|label| (label, "api")));
        j.parent = parent.into();
        let tx = c.transaction().unwrap();
        session(&tx, child, Some(parent));
        j.insert_with_kind(&tx, 0, kind).unwrap();
        tx.commit().unwrap();
        j
    };
    let lead = insert(&mut c, "owner", "lead", "root-run", TeamKind::Lead, None);
    let member = insert(&mut c, "lead", "member", "lead-first-turn", TeamKind::Resident, None);
    insert(&mut c, "lead", "helper", "lead-later-turn", TeamKind::OneShot, Some("label-member"));
    insert(&mut c, "owner", "reviewer", "root-run", TeamKind::Review, None);
    settle(&mut c, &member, "failed");
    resume(&mut c, &member, "retry-member");
    assert_eq!(team::resident_phase(&c, &lead.child).unwrap(), None);
    settle(&mut c, &lead, "failed");
    assert_eq!(
        team::resident_phase(&c, "member").unwrap().as_deref(),
        Some("running"),
        "a failed lead attempt is not a completed card"
    );
    resume(&mut c, &lead, "retry-lead");
    assert_eq!(team::team_for_child(&c, "member").unwrap().as_deref(), Some("root-run"));
    assert_eq!(team::owner_for_card(&c, "member").unwrap().as_deref(), Some("lead"));
    for (id, kind) in [
        ("lead", TeamKind::Lead),
        ("member", TeamKind::Resident),
        ("helper", TeamKind::OneShot),
        ("reviewer", TeamKind::Review),
    ] {
        assert_eq!(team::kind_for_card(&c, id).unwrap(), Some(kind));
    }
    assert_eq!(team::read_board(&c, "root-run", "lead").unwrap()["cards"].as_array().unwrap().len(), 3);
    publish(&mut c, "member", Some("api"), "fixture contract", None);
    assert!(team::offer(&c, "helper").unwrap().unwrap().text.contains("fixture contract"));
    // Two leads may pick the same child label. Reading evidence or naming a question
    // recipient must select our own writer, not whichever job SQLite encounters first.
    insert(&mut c, "owner", "lead-b", "root-run", TeamKind::Lead, None);
    insert(&mut c, "lead-b", "member-b", "b-turn", TeamKind::OneShot, None);
    c.execute(
        "UPDATE session SET settings_json=json_set(settings_json,'$.subagent_name','writer')
        WHERE id IN ('member','member-b')",
        [],
    )
    .unwrap();
    assert_eq!(team::resolve_for_actor(&c, "lead-b", false, Some("writer")).unwrap(), "member-b");
    assert_eq!(team::resolve_card(&c, "root-run", "writer", "helper").unwrap().as_deref(), Some("member"));
    assert!(team::resolve_card(&c, "root-run", "writer", "owner").is_err());
    assert_eq!(team::resolve_card(&c, "root-run", "member-b", "owner").unwrap().as_deref(), Some("member-b"));
}

#[test]
fn lead_acceptance_waits_for_active_members_and_processed_results() {
    fn insert(
        c: &mut Connection,
        parent: &str,
        child: &str,
        kind: TeamKind,
        acceptance: Option<team::TeamAcceptance>,
    ) -> BackgroundSubagentJob {
        let mut j = spec("board", child, None);
        j.parent = parent.into();
        j.team.as_mut().unwrap().acceptance = acceptance;
        let tx = c.transaction().unwrap();
        session(&tx, child, Some(parent));
        j.insert_with_kind(&tx, 0, kind).unwrap();
        tx.commit().unwrap();
        j
    }
    let mut c = db();
    let named = insert(
        &mut c,
        "owner",
        "named",
        TeamKind::Lead,
        Some(team::TeamAcceptance::NamedTest { command: "test fixture".into(), cwd: "src".into(), exact_pytest: None }),
    );
    let judgment = insert(&mut c, "owner", "judgment", TeamKind::Lead, None);
    let first = insert(&mut c, "named", "named-member", TeamKind::OneShot, None);
    let second = insert(&mut c, "judgment", "judged-member", TeamKind::Resident, None);
    let handle = team::evidence_handle("judgment", artifact(&mut c, &judgment));
    let check = start(&mut c, &named);
    end(&mut c, &check, Some(0));
    settle(&mut c, &named, "succeeded");
    settle(&mut c, &judgment, "succeeded");
    let assert_blocked = |c: &mut Connection| {
        assert!(team::lead_has_pending_members(c, "named").unwrap());
        assert_eq!(state(c, "named"), "needs_work");
        assert_eq!(state(c, "judgment"), "needs_work");
        let tx = c.transaction().unwrap();
        let err = team::accept(&tx, "owner", "judgment", &handle).unwrap_err();
        assert!(err.to_string().contains("unprocessed member reports"));
    };
    assert_blocked(&mut c);
    // Member success and terminal failure both have durable reports the lead must process.
    settle(&mut c, &first, "succeeded");
    settle(&mut c, &second, "failed");
    assert_blocked(&mut c);

    let tx = c.transaction().unwrap();
    harness_store::mark_job_notification_delivered_in_tx(&tx, &format!("notif-subagent-{}", first.id), 20).unwrap();
    tx.commit().unwrap();
    assert_eq!(state(&c, "named"), "accepted");
    assert_eq!(state(&c, "judgment"), "needs_work", "another lead cannot acknowledge our member");
    let tx = c.transaction().unwrap();
    harness_store::mark_job_notification_delivered_in_tx(&tx, &format!("notif-subagent-{}", second.id), 20).unwrap();
    tx.commit().unwrap();
    assert_eq!(state(&c, "judgment"), "ready_to_verify");
    let tx = c.transaction().unwrap();
    assert_eq!(team::accept(&tx, "owner", "judgment", &handle).unwrap()["accepted"], true);
    tx.commit().unwrap();
}

#[test]
fn lead_gate_tracks_the_actual_latest_member_attempt_even_if_its_card_stays_accepted() {
    let mut c = db();
    let mut lead = spec("board", "lead", None);
    lead.team.as_mut().unwrap().acceptance =
        Some(team::TeamAcceptance::NamedTest { command: "test fixture".into(), cwd: "src".into(), exact_pytest: None });
    let mut member = spec("lead-turn", "member", None);
    member.parent = "lead".into();
    member.team.as_mut().unwrap().acceptance = lead.team.as_ref().unwrap().acceptance.clone();
    let tx = c.transaction().unwrap();
    session(&tx, "lead", Some("owner"));
    lead.insert_with_kind(&tx, 0, TeamKind::Lead).unwrap();
    session(&tx, "member", Some("lead"));
    member.insert_with_kind(&tx, 0, TeamKind::OneShot).unwrap();
    tx.commit().unwrap();
    let check = start(&mut c, &member);
    end(&mut c, &check, Some(0));
    settle(&mut c, &member, "succeeded");
    assert_eq!(state(&c, "member"), "accepted");
    let tx = c.transaction().unwrap();
    harness_store::mark_job_notification_delivered_in_tx(&tx, "notif-subagent-job-member", 11).unwrap();
    tx.commit().unwrap();
    assert!(!team::lead_has_pending_members(&c, "lead").unwrap());
    let retry = resume(&mut c, &member, "retry-member");
    assert_eq!(state(&c, "member"), "accepted");
    assert!(team::lead_has_pending_members(&c, "lead").unwrap());
    settle(&mut c, &retry, "cancelled");
    assert!(team::lead_has_pending_members(&c, "lead").unwrap(), "Stop still leaves a report");
    let tx = c.transaction().unwrap();
    // Rollback invalidates the attempt and withdraws its notice; verified work stays accepted.
    tx.execute(
        "UPDATE job SET spec_json=json_set(spec_json,'$.rollback_cancel',json('true')) WHERE id=?1",
        [&retry.id],
    )
    .unwrap();
    tx.commit().unwrap();
    assert!(!team::lead_has_pending_members(&c, "lead").unwrap());
}

// Replay the event/request ordering with synthetic files and content. Use the
// actual journal writers and directed reader; a failed send has no sent receipt.
fn contract_replay_store() -> (tempfile::TempDir, harness_store::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','synthetic','synthetic',0)",
                [],
            )?;
            session(tx, "owner", None);
            session(tx, "ui", Some("owner"));
            session(tx, "shell", Some("owner"));
            spec("board", "ui", None).insert(tx, 0)?;
            let mut shell = spec("board", "shell", Some(("ui", "ui-shell")));
            shell.team.as_mut().unwrap().needs.as_mut().unwrap().paths = vec!["types.ts".into(), "settings.ts".into()];
            shell.insert(tx, 0)
        })
        .unwrap();
    (dir, store)
}

fn applied(store: &harness_store::Store, path: &str, at: i64, before: &[u8], after: &[u8], prepared: bool) {
    use harness_store::{CompletePreparedFileChangeRequest, RecordFileChangeRequest};
    use harness_types::{ChangeId, EventId, SessionId, WorkspaceId};
    let change_id = ChangeId::new(format!("change-{at}-{path}"));
    let session_id = SessionId::new("ui");
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: change_id.clone(),
            session_id: session_id.clone(),
            workspace_id: WorkspaceId::new("ws"),
            call_id: None,
            source_checkpoint_id: None,
            path_display: path.into(),
            path_key: path.into(),
            operation: "replace".into(),
            before_bytes: Some(before.to_vec()),
            after_bytes: (!prepared).then(|| after.to_vec()),
            unified_diff: String::new(),
            phase: if prepared { "prepared" } else { "applied" }.into(),
            event_id: EventId::new(format!("write-{at}-{path}")),
            at_ms: at,
        })
        .unwrap();
    if prepared {
        assert!(notice_offer(store).is_none(), "a prepared change is not a delivery");
        store
            .complete_prepared_file_change(CompletePreparedFileChangeRequest {
                change_id,
                session_id,
                after_bytes: Some(after.to_vec()),
                unified_diff: String::new(),
                event_id: EventId::new(format!("applied-{at}-{path}")),
                at_ms: at,
            })
            .unwrap();
    }
}

fn notice_offer(store: &harness_store::Store) -> Option<team::TeamOffer> {
    store.read_with(|db| team::offer(db, "shell")).unwrap()
}

fn assert_contract_offer(offer: &team::TeamOffer, types: &[u8], settings: &[u8]) {
    let short = |bytes: &[u8]| blake3::hash(bytes).to_hex().as_str()[..12].to_owned();
    let lines = offer.text.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "expected one merged notice: {}", offer.text);
    assert_eq!(lines[0], "[Team updates]");
    let body: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(
        body,
        json!({"kind":"contract_changed","from":"label-ui","key":"ui-shell",
        "revision":offer.through,"files":[{"path":"settings.ts","version":short(settings)},
                                         {"path":"types.ts","version":short(types)}],
        "text":"Reread these files before editing code that depends on them."})
    );
}

#[test]
fn contract_notice_replay_sent_then_revert_and_unsent_then_revert() {
    for forward_send in [Some(true), Some(false), None] {
        let (_dir, store) = contract_replay_store();
        assert!(notice_offer(&store).is_none());
        applied(&store, "types.ts", 1, b"types r1", b"types r2", true);
        applied(&store, "settings.ts", 1, b"settings r1", b"settings r2", false);
        // Shell's next assembly before the stale write.
        let through = if let Some(sent) = forward_send {
            let forward = notice_offer(&store).unwrap();
            assert_contract_offer(&forward, b"types r2", b"settings r2");
            let through = forward.through;
            if sent {
                store.write_with(move |tx, _| team::advance(tx, "shell", through)).unwrap();
                assert!(notice_offer(&store).is_none());
            } else {
                assert_eq!(notice_offer(&store).unwrap(), forward);
            }
            through
        } else {
            // No request boundary at all before the revert.
            store
                .read_with(|db| {
                    Ok(db.query_row("SELECT max(seq) FROM team_fact WHERE kind='contract_changed'", [], |r| r.get(0))?)
                })
                .unwrap()
        };
        applied(&store, "types.ts", 2, b"types r2", b"types r1", false);
        applied(&store, "settings.ts", 2, b"settings r2", b"settings r1", false);
        // Shell's first assembly after the revert: no stale version, even if r2 was offered.
        let restored = notice_offer(&store).unwrap();
        assert!(restored.through > through);
        assert_contract_offer(&restored, b"types r1", b"settings r1");
        assert_eq!(store.read_with(|db| team::offer_window(db, "shell")).unwrap().unwrap(), restored);
        let stored: i64 = store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM team_fact WHERE kind='contract_changed' AND seq<=?1",
                    [through],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(stored, 2, "earlier notices are never rewritten");
        store.write_with(move |tx, _| team::advance(tx, "shell", restored.through)).unwrap();
        assert!(notice_offer(&store).is_none());
        store.shutdown().unwrap();
    }
}

#[test]
fn contract_notice_undeclared_file_sends_nothing() {
    let (_dir, store) = contract_replay_store();
    applied(&store, "unrelated.ts", 1, b"before", b"after", false);
    assert!(notice_offer(&store).is_none());
    store.shutdown().unwrap();
}

#[test]
fn contract_notice_page_does_not_advance_past_intervening_facts() {
    let (_dir, store) = contract_replay_store();
    applied(&store, "types.ts", 1, b"r1", b"r2", false);
    store
        .write_with(|tx, _| {
            for i in 0..9 {
                team::post_fact(tx, "ui", Some("ui-shell"), &format!("Explanation {i}"), None)?;
            }
            Ok(())
        })
        .unwrap();
    applied(&store, "types.ts", 2, b"r2", b"r1", false);
    let offer = notice_offer(&store).unwrap();
    assert_eq!(offer.text.matches("contract_changed").count(), 1);
    assert_eq!(offer.text.matches("Explanation").count(), 9);
    assert!(!offer.text.contains(&blake3::hash(b"r2").to_hex().as_str()[..12]));
    store.write_with(move |tx, _| team::advance(tx, "shell", offer.through)).unwrap();
    assert!(notice_offer(&store).is_none());
    store.shutdown().unwrap();
}

#[test]
fn resident_queues_standby_contract_updates_and_releases_per_lead_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let lead = store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','synthetic','synthetic',0)",
                [],
            )?;
            session(tx, "owner", None);
            session(tx, "lead", Some("owner"));
            let lead = spec("board", "lead", None);
            lead.insert_with_kind(tx, 1, TeamKind::Lead)?;
            for (id, kind, need) in [
                ("ui", TeamKind::OneShot, None),
                ("shell", TeamKind::Resident, Some(("ui", "ui-shell"))),
                ("once", TeamKind::OneShot, Some(("ui", "ui-shell"))),
            ] {
                session(tx, id, Some("lead"));
                let mut child = spec("lead-turn", id, need);
                child.parent = "lead".into();
                if let Some(need) = &mut child.team.as_mut().unwrap().needs {
                    need.paths = vec!["types.ts".into(), "settings.ts".into()];
                }
                child.insert_with_kind(tx, 2, kind)?;
            }
            Ok(lead)
        })
        .unwrap();
    let phase = || store.read_with(|db| team::resident_phase(db, "shell")).unwrap().unwrap();
    assert_eq!(phase(), "running");
    let old = store.write_with(|tx,_| {
        let seq = 1;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES ('read-old','shell',?1,'tool.state',1,0,'{\"name\":\"read\",\"state\":\"completed\",\"output\":\"old artifact\"}')",[seq])?;
        assert!(team::register_read(tx,"shell","job-shell",seq)?);
        tx.execute("INSERT INTO ledger_note(id,session_id,kind,content,source_event_id,created_at_ms,updated_at_ms)
            VALUES ('resident-note','shell','progress','initial resident ledger','read-old',1,1)",[])?;
        tx.execute("UPDATE job SET state='succeeded' WHERE id IN ('job-shell','job-once')",[])?;
        let accepted = team::accept(tx,"lead","shell",&team::evidence_handle("shell",seq))?;
        assert_eq!(accepted["accepted"],true);
        Ok(seq)
    }).unwrap();
    assert_eq!(phase(), "standby");
    store
        .write_with(|tx, _| {
            tx.execute("INSERT INTO quota_wait VALUES ('shell','test','test','test',unixepoch()*1000+60000,1)", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(phase(), "quota_paused");
    store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM quota_wait WHERE session_id='shell'", [])?;
            assert_eq!(team::post_fact(tx, "ui", Some("ui-shell"), "STANDBY_FACT", None)?["route"], "contract");
            Ok(())
        })
        .unwrap();
    applied(&store, "types.ts", 1, b"v1", b"v2", false);
    applied(&store, "settings.ts", 1, b"s1", b"s2", false);
    applied(&store, "types.ts", 2, b"v2", b"v1", false);
    assert!(notice_offer(&store).is_none(), "standby does not assemble a request");
    assert!(store.read_with(|db| team::offer(db, "once")).unwrap().is_none());
    let resumed = store
        .write_with(|tx, _| {
            let mut next = spec("lead-next", "shell", None);
            next.id = "shell-resume".into();
            next.parent = "lead".into();
            next.team = None;
            next.insert(tx, 3)?;
            Ok(next)
        })
        .unwrap();
    let ledger = store
        .read_with(|db| {
            Ok(db
                .query_row("SELECT content FROM ledger_note WHERE session_id='shell'", [], |r| r.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(ledger, "initial resident ledger");
    let offer = notice_offer(&store).unwrap();
    assert_eq!(offer.text.matches("STANDBY_FACT").count(), 1);
    assert_eq!(offer.text.matches("contract_changed").count(), 1);
    assert!(offer.text.contains("settings.ts") && offer.text.contains("types.ts"));
    assert!(!offer.text.contains(&blake3::hash(b"v2").to_hex().as_str()[..12]));
    let lead_for_release = lead.clone();
    store.write_with(move |tx,_| {
        team::advance(tx,"shell",offer.through)?;
        tx.execute("UPDATE job SET state='succeeded' WHERE id=?1",[&resumed.id])?;
        let rejected=team::accept(tx,"lead","shell",&team::evidence_handle("shell",old))?;
        assert_eq!(rejected["accepted"],false,"old evidence cannot accept a resumed job");
        let mut next = spec("lead-next","once",None);
        next.id="once-resume".into();
        next.parent="lead".into();
        next.team=None;
        next.insert(tx,4)?;
        tx.execute("UPDATE job SET state='succeeded' WHERE id IN ('once-resume','job-ui')",[])?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES ('lead-read','lead',1,'tool.state',1,0,'{\"name\":\"read\",\"state\":\"completed\",\"output\":\"lead deliverable\"}')",[])?;
        assert!(team::register_read(tx,"lead",&lead_for_release.id,1)?);
        tx.execute("UPDATE job SET state='succeeded' WHERE id=?1",[&lead_for_release.id])?;
        assert_eq!(team::resident_phase(tx,"shell")?.as_deref(),Some("standby"));
        let accepted=team::accept(tx,"owner","lead",&team::evidence_handle("lead",1))?;
        assert_eq!(accepted["accepted"],true);
        assert_eq!(team::resident_phase(tx,"shell")?.as_deref(),Some("released"));
        let mut reopened = lead_for_release;
        reopened.id="lead-reopened".into();
        reopened.team=None;
        reopened.insert(tx,5)?;
        Ok(())
    }).unwrap();
    assert_eq!(phase(), "released", "an old resident is not reattached when its lead reopens");
    let rejected = store
        .write_with(|tx, _| {
            let mut next = spec("reopened-turn", "shell", None);
            next.id = "released-retry".into();
            next.parent = "lead".into();
            next.team = None;
            next.insert(tx, 6)?;
            Ok(())
        })
        .unwrap_err();
    assert!(rejected.to_string().contains("was released"));

    assert!(
        store.read_with(|db| team::offer(db, "once")).unwrap().is_none(),
        "one-shot does not inherit standby deltas"
    );
    store.shutdown().unwrap();
}

#[test]
fn root_quota_inbox_migration_preserves_links_and_acknowledged_sequence() {
    use harness_store::{apply_migrations_with, MIGRATIONS};
    let mut c = Connection::open_in_memory().unwrap();
    let old = MIGRATIONS.iter().position(|m| m.version == 30).unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..old]).unwrap();
    c.execute(
        "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','synthetic','synthetic',0)",
        [],
    )
    .unwrap();
    session(&c, "owner", None);
    session(&c, "root-without-card", None);
    job(&mut c, "board", "producer", None);
    c.execute(
        "INSERT INTO team_fact(seq,producer,body,owner_fallback,kind,actor,recipient) VALUES
        (10,'producer','question',0,'question','producer','owner'),
        (100,'producer','already removed',0,'quota_notice','harness','root-without-card')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO team_fact(seq,producer,body,owner_fallback,kind,actor,recipient,question) VALUES
        (11,'producer','answer',0,'decision','owner','producer',10)",
        [],
    )
    .unwrap();
    c.execute("INSERT INTO team_owner_cursor VALUES ('root-without-card',100)", []).unwrap();
    c.execute("DELETE FROM team_fact WHERE seq=100", []).unwrap();
    apply_migrations(&mut c).unwrap();
    assert_eq!(c.query_row("SELECT question FROM team_fact WHERE seq=11", [], |r| r.get::<_, i64>(0)).unwrap(), 10);
    let tx = c.transaction().unwrap();
    tx.execute(
        "INSERT INTO team_fact(body,owner_fallback,kind,actor,recipient) VALUES
        ('root warning',0,'quota_notice','harness','root-without-card')",
        [],
    )
    .unwrap();
    let offer = team::offer(&tx, "root-without-card").unwrap().unwrap();
    assert!(offer.through > 100 && offer.text.contains("root warning"));
    assert!(team::offer(&tx, "owner").unwrap().unwrap().text.contains("question"));
    team::advance(&tx, "root-without-card", offer.through).unwrap();
    assert!(team::offer(&tx, "root-without-card").unwrap().is_none());
}

#[test]
fn team_panel_usage_counts_each_attempt_once_and_separates_keeper() {
    let mut db = db();
    let tx = db.transaction().unwrap();
    let test = |tx: &rusqlite::Transaction<'_>| -> Result<(), harness_store::StoreError> {
        use harness_store::metering::{project_event_in_tx, project_subagent_usage_in_tx};
        let meter = |owner: &str, key: &str, tier: &str, output, terminal| {
            project_subagent_usage_in_tx(
                tx,
                owner,
                &json!({
                    "call_id":"provider-can-repeat-this", "usage_request_key":key,
                    "tier":tier,"provider":"fake","model":"fake-model",
                    "usage":harness_types::TokenUsage { output_tokens:output, ..Default::default() }
                }),
                1,
                terminal,
            )
        };
        for (id, owner) in [("lead", "owner"), ("member", "lead"), ("other", "owner")] {
            session(tx, id, Some(owner));
        }
        spec("board", "lead", None).insert_with_kind(tx, 1, TeamKind::Lead)?;
        let mut member = spec("lead-turn", "member", None);
        member.parent = "lead".into();
        member.insert_with_kind(tx, 2, TeamKind::Resident)?;
        spec("another-board", "other", None).insert_with_kind(tx, 3, TeamKind::OneShot)?;
        meter("owner", "lead", "xhigh", 30, Some("succeeded"))?;
        for (key, out) in [("member", 7), ("member-run-2", 11), ("member-run-3", 13)] {
            meter("lead", key, "high", 1, None)?;
            meter("lead", key, "high", out, Some("succeeded"))?;
            meter("lead", key, "high", 1000, None)?; // a late checkpoint must not replace final
        }
        meter("owner", "other", "high", 2000, Some("succeeded"))?;
        meter("lead", "ordinary-non-team", "high", 4000, Some("succeeded"))?;
        project_event_in_tx(
            tx,
            "lead",
            "cache.keepalive",
            None,
            &json!({
                "request_key":"probe-1","child_session_id":"member","provider":"fake","model":"fake-model",
                "status":"succeeded","cost_usd":0.001,
                "usage":harness_types::TokenUsage { output_tokens:1,cache_read_tokens:1200,..Default::default() }
            }),
            7,
        )?;
        let board = team::usage_by_tier(tx, "board")?;
        assert_eq!(board["tiers"]["xhigh"]["output"], 30);
        assert_eq!(board["tiers"]["xhigh"]["attempts"].as_array().unwrap().len(), 1);
        assert_eq!(board["tiers"]["high"]["output"], 31);
        let attempts = board["tiers"]["high"]["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 3);
        assert!(attempts.iter().all(|attempt| attempt["partial"] == false));
        assert_eq!(board["keeper"]["cache_read"], 1200);
        assert_eq!(board["keeper"]["output"], 1);
        assert_eq!(board["keeper"]["cost_usd"], 0.001);
        assert_eq!(board["keeper"]["attempts"].as_array().unwrap().len(), 1);
        Ok(())
    };
    test(&tx).unwrap();
}
