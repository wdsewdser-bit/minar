//! Archiving and deleting a session that still has work in the background.

use super::super::test_support::{command, Fixture};
use super::*;
use harness_tools::{CancelToken, JobKind, JobRegistry, JobState};

/// The two ways in which a session goes away.
const WAYS: [&str; 2] = ["archive", "delete"];

async fn remove(f: &Fixture, way: &str, sid: &str) -> Result<Value> {
    let mut params = json!({"session_id": sid, "expected_seq": f.seq(sid)});
    if way == "delete" {
        return f.service.session_delete(&f.admin, command("remove", params)).await;
    }
    params["archived"] = json!(true);
    f.service.session_archive(&f.admin, command("remove", params)).await
}

fn create(f: &Fixture, title: &str) -> String {
    let params = command(&format!("create-{title}"), json!({"workspace_id": "isolated", "title": title}));
    f.service.session_create(&f.admin, params).unwrap()["session_id"].as_str().unwrap().to_owned()
}

fn message(sid: &str, id: &str) -> Value {
    let content = json!([{"type": "text", "text": "go on"}]);
    command(id, json!({"session_id": sid, "skip_prefetch": true, "content": content}))
}

fn state_of(f: &Fixture, sid: &str) -> Option<String> {
    let sql = "SELECT (SELECT state FROM session WHERE id=?1)";
    f.service.store.read_with(|c| Ok(c.query_row(sql, [sid], |r| r.get(0))?)).unwrap()
}

/// A background job that a finished turn left behind. It ends only when the test says so.
struct LeftoverJob {
    jobs: JobRegistry,
    id: harness_types::JobId,
    cancel: CancelToken,
}

impl LeftoverJob {
    async fn start(f: &Fixture, sid: &str) -> Self {
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "started".into() }]);
        f.service.turn_send(&f.admin, message(sid, "start")).await.unwrap();
        f.finalized(sid).await;
        f.until("the end of the turn", || !f.service.pending_submissions.lock().unwrap().contains_key(sid)).await;
        let run = f.events(sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
        let jobs = {
            let sessions = f.service.sessions.lock().unwrap();
            let gateway = sessions[sid].session_tool_runner.gateway.lock().unwrap();
            gateway.jobs().clone()
        };
        let cancel = CancelToken::new();
        let id = jobs.register_bridge_job(JobKind::Exec, "a long build".into(), cancel.clone(), &run);
        assert!(jobs.promote(&id).unwrap());
        Self { jobs, id, cancel }
    }

    fn end(&self) {
        self.jobs.finish_job(&self.id, JobState::Cancelled, None, vec![], None);
    }
}

#[harness_fixture_test::test]
async fn other_sessions_can_be_changed_while_a_job_of_the_session_stops() {
    for way in WAYS {
        let f = Fixture::new();
        let (sid, other) = (create(&f, "goes"), create(&f, "stays"));
        let job = LeftoverJob::start(&f, &sid).await;
        let meanwhile = async {
            f.until("the stop of the job", || job.cancel.is_cancelled()).await;
            let denied = f.service.turn_send(&f.admin, message(&sid, "too-late")).await;
            let patch = json!({"session_id": other, "expected_seq": f.seq(&other), "patch": {"title": "Renamed"}});
            let rename = f.service.session_update(&f.admin, command("rename", patch));
            let renamed = tokio::time::timeout(Duration::from_secs(60), rename).await;
            job.end();
            renamed.unwrap_or_else(|_| panic!("{way}: another session waits for the job")).unwrap();
            assert_eq!(denied.unwrap_err().message, "SESSION_BUSY", "{way}");
        };
        let (removed, ()) = tokio::join!(remove(&f, way, &sid), meanwhile);
        removed.unwrap();
        // The end of a job usually wakes its session. This one must not run again.
        assert!(f.service.live_handle(&sid).is_none(), "{way}");
        assert!(f.events(&sid, "run.started").len() <= 1, "{way}");
        assert_eq!(state_of(&f, &sid), (way == "archive").then(|| "archived".to_owned()));
        f.shutdown().await;
    }
}

#[harness_fixture_test::test(start_paused = true)]
async fn a_job_that_does_not_stop_leaves_the_session_as_it_was() {
    for way in WAYS {
        let f = Fixture::new();
        let sid = create(&f, "stays");
        let job = LeftoverJob::start(&f, &sid).await;
        let removed = tokio::time::timeout(Duration::from_secs(120), remove(&f, way, &sid)).await;
        let refused = removed.unwrap_or_else(|_| panic!("{way} waits without end")).unwrap_err();
        assert_eq!(refused.message, "JOB_STOP_TIMEOUT", "{way}");
        assert!(job.cancel.is_cancelled());
        assert!(f.service.live_handle(&sid).is_some());
        assert_eq!(state_of(&f, &sid).as_deref(), Some("idle"), "{way}");
        f.service.reject_while_rewinding(&sid).unwrap();
        f.shutdown().await;
    }
}

#[harness_fixture_test::test]
async fn a_repeated_request_gets_the_answer_of_the_first() {
    for way in WAYS {
        let f = Fixture::new();
        let sid = create(&f, "goes");
        f.service.ensure_session(&sid).unwrap();
        let (first, second) = tokio::join!(remove(&f, way, &sid), remove(&f, way, &sid));
        let first = first.unwrap();
        assert_eq!(second.unwrap(), first, "{way}");
        assert_eq!(f.events("global", "session.deleted").len(), usize::from(way == "delete"));
        f.shutdown().await;
    }
}

#[harness_fixture_test::test]
async fn archiving_ends_the_runtime_of_all_descendants() {
    let f = Fixture::new();
    let family = ["parent", "child", "grandchild"].map(|title| create(&f, title));
    for pair in family.windows(2) {
        let (parent, child) = (pair[0].clone(), pair[1].clone());
        let adopt = move |tx: &rusqlite::Transaction<'_>, _: &Path| {
            tx.execute("UPDATE session SET parent_session_id=?1 WHERE id=?2", (&parent, &child))?;
            Ok(())
        };
        f.service.store.write_with(adopt).unwrap();
    }
    for sid in &family {
        f.service.ensure_session(sid).unwrap();
    }
    remove(&f, "archive", &family[0]).await.unwrap();
    for sid in &family {
        assert_eq!(state_of(&f, sid).as_deref(), Some("archived"));
        assert!(f.service.live_handle(sid).is_none(), "{sid} still has its actor");
        assert!(f.service.registry.bridge_mcp().session_env(sid).is_err(), "{sid} can still call tools");
    }
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_in_memory_outlives_the_session() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let archive = json!({ "session_id": sid, "expected_seq": f.seq(&sid), "archived": true });
    f.service.session_archive(&f.admin, command("archive", archive)).await.unwrap();
    assert!(!f.service.sessions.lock().unwrap().contains_key(&sid));

    let delete = json!({ "session_id": sid, "expected_seq": f.seq(&sid) });
    f.service.session_delete(&f.admin, command("delete", delete)).await.unwrap();
    assert!(!f.service.session_init_locks.lock().unwrap().contains_key(&sid));
    assert!(!f.service.session_gates.lock().unwrap().contains_key(&sid));
    assert!(!f.service.usage_projections.lock().unwrap().contains_key(&sid));
    assert!(!f.service.registry.subagent_projections.lock().unwrap().contains_key(&sid));
    assert!(!f.service.registry.safety_window_switch.lock().unwrap().contains(&sid));
}
