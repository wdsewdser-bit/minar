//! Jobs of the store: no running session knows them.

use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};

fn store_job(f: &Fixture, sid: &str, id: &str, state: &str, updated_at_ms: i64) {
    let (sid, id, state) = (sid.to_owned(), id.to_owned(), state.to_owned());
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO job (id, session_id, kind, state, spec_json, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'exec', ?3, '{\"command\":\"echo hi\"}', ?4, ?4)",
                (&id, &sid, &state, updated_at_ms),
            )?;
            Ok(())
        })
        .unwrap();
}

fn listed(f: &Fixture, params: Value) -> Vec<String> {
    let reply = f.service.job_list(params).unwrap();
    reply["jobs"].as_array().unwrap().iter().map(|job| job["job_id"].as_str().unwrap().to_owned()).collect()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_job_is_listed_however_many_finished_ones_are_newer() {
    let f = Fixture::new();
    let sid = f.create();
    store_job(&f, &sid, "running", "running", 1);
    store_job(&f, &sid, "done", "succeeded", 2);
    store_job(&f, &sid, "unclear", "uncertain", 3);
    assert_eq!(listed(&f, json!({ "session_id": sid, "limit": 2 })), ["unclear", "done"]);
    assert_eq!(listed(&f, json!({ "session_id": sid, "limit": 2, "include_finished": false })), ["running"]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_job_that_nothing_runs_is_closed_and_the_session_hears_of_it() {
    let f = Fixture::new();
    let sid = f.create();
    store_job(&f, &sid, "left-over", "running", 1);
    let stop = command("stop", json!({ "job_id": "left-over" }));
    let closed = f.service.job_cancel(&f.admin, stop.clone()).unwrap();
    assert_eq!(closed, json!({ "job_id": "left-over", "cancelled": true, "state": "cancelled" }));
    assert_eq!(f.events(&sid, "job.changed"), [json!({ "job_id": "left-over", "state": "cancelled" })]);

    // The same command again gets the same reply; a new one finds the job over.
    assert_eq!(f.service.job_cancel(&f.admin, stop).unwrap(), closed);
    let again = f.service.job_cancel(&f.admin, command("stop-again", json!({ "job_id": "left-over" }))).unwrap();
    assert_eq!(again, json!({ "job_id": "left-over", "cancelled": false, "state": "cancelled" }));
    assert_eq!(f.events(&sid, "job.changed").len(), 1);

    let elsewhere = command("stop-elsewhere", json!({ "job_id": "left-over", "session_id": "ses_other" }));
    assert_eq!(f.service.job_cancel(&f.admin, elsewhere).unwrap_err().code, Error::not_found().code);
}
