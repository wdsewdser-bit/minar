use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;
use harness_runtime::actor::SessionActorState;
use harness_tools::{JobKind, JobRegistry, JobState};
use harness_types::TokenUsage;
use tokio::sync::watch;

mod delivery;
mod failures;
mod job_wait;
mod jobs;
mod recovery;
mod subagent_results;

fn worker_state(svc: &RuntimeService, sid: &str) -> (JobRegistry, watch::Receiver<u64>) {
    let sessions = svc.sessions.lock().unwrap();
    let st = &sessions[sid];
    let jobs = st.session_tool_runner.gateway.lock().unwrap().jobs().clone();
    (jobs, st._job_notifications.rounds.clone())
}

async fn wait_round(rounds: &mut watch::Receiver<u64>, round: u64) {
    tokio::time::timeout(Duration::from_secs(10), rounds.wait_for(|n| *n >= round))
        .await
        .expect("job wake did not drain the queue")
        .unwrap();
}

/// The receipt of a notice, once a turn has taken it. `rounds` does not count a delivery to a busy session.
async fn delivered(f: &Fixture, id: &str) -> harness_store::JobNotificationRecord {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match f.service.store.get_job_notification(id).unwrap() {
                Some(notice) if notice.delivered_at.is_some() => return notice,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{id} was not delivered"))
}

/// Wait until the notice is queued behind the running turn, whose request is out by then.
async fn queued_behind_the_run(f: &Fixture, sid: &str, handle: &SessionActorHandle) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(sid, "input.enqueued").is_empty()
            || handle.snapshot().await.unwrap().pending_turns != 1
            || f.model.requests.lock().unwrap().is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the notice was not queued while the turn was running");
    assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Running);
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
}

fn script_reply(f: &Fixture) {
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta { text: "The background job completed.".into() }]);
}

fn script_metered_reply(f: &Fixture) {
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "The background job completed.".into() },
        ModelEvent::Usage {
            usage: TokenUsage { input_tokens: 96, output_tokens: 17, cache_read_tokens: 32, ..Default::default() },
        },
    ]);
}

fn seed_origin(f: &Fixture, sid: &str, run: &str) {
    append_internal_event(
        &f.service.dispatcher,
        sid,
        "run.started",
        Some(run),
        json!({"tier":"med"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    append_internal_event(
        &f.service.dispatcher,
        sid,
        "run.finished",
        Some(run),
        json!({"status":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
}

fn insert_subagent_job(f: &Fixture, sid: &str, id: &str, child: &str, at: i64) {
    let job = harness_store::job_notifications::BackgroundSubagentJob {
        team: None,
        id: id.into(),
        parent: sid.into(),
        child: child.into(),
        origin_run: "origin".into(),
        call: id.into(),
    };
    f.service
        .store
        .write_with(move |tx, _| {
            job.insert(tx, at)?;
            Ok(())
        })
        .unwrap();
}

fn enqueue_subagent_result(f: &Fixture, sid: &str, job: &str, child: &str, output: &str, deferred: bool, at: i64) {
    let payload = json!({"job_id":child,"job_kind":"subagent","child_id":child,
        "status":if deferred || job == "old" { "failed" } else { "succeeded" },
        "summary":output,"output":output,"deferred_until_user":deferred});
    assert!(f
        .service
        .store
        .enqueue_job_notification(&format!("notif-subagent-{job}"), sid, "job.subagent", &payload.to_string(), at)
        .unwrap());
}

async fn submit_deferred_results_turn(f: &Fixture, sid: &str, label: &str) {
    let expected = f.events(sid, "run.finished").len() + 1;
    script_reply(f);
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                label,
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":label}]
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(sid, "run.finished").len() < expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(sid, "run.finished").last().unwrap()["status"], "succeeded");
}

fn latest_deferred_notes(f: &Fixture) -> Vec<String> {
    let requests = f.model.requests.lock().unwrap();
    let user = requests.last().unwrap().messages.iter().rfind(|m| matches!(m.source, Provenance::User { .. })).unwrap();
    user.blocks
        .iter()
        .filter_map(|b| match b {
            Block::HarnessNote { source, text } if source == "background_job" => Some(text.clone()),
            _ => None,
        })
        .collect()
}
