//! Children that work during the switch: each has one turn, and its parent gets each report once.

use std::fs;

use super::records::{History, Records};
use super::rig::{Play, Releases, Rig};
use super::PROMPT;

/// Plays the script up to the point where the children work.
async fn begin(script: &str, files: &[(&str, &str)]) -> Rig {
    let mut rig = Releases::stage().start(Play { script, files, ..Default::default() }).await;
    rig.send(PROMPT).await;
    rig.script_at("child_works").await;
    rig
}

/// The histories of the children, one for each dispatch.
fn children(records: &Records) -> Vec<(String, History)> {
    let started = records.history.all("subagent.started").into_iter();
    let children = started.map(|(_, event)| {
        let id = event.data["child_id"].as_str().unwrap().to_owned();
        let history = History::read(&records.store, &id);
        assert_eq!(history.turns(), 1, "{id}");
        (id, history)
    });
    children.collect()
}

/// The parent has one job for this child, which succeeded, and heard of it once.
fn assert_one_report(records: &Records, child: &str) {
    let counts = records.store.read_with(|db| {
        let jobs: u64 = db.query_row(
            "SELECT COUNT(*) FROM job
             WHERE session_id=?1 AND kind='subagent' AND json_extract(spec_json,'$.child_id')=?2",
            (&records.session, child),
            |row| row.get(0),
        )?;
        let reports: u64 = db.query_row(
            "SELECT COUNT(*) FROM job j JOIN job_notification n ON n.id='notif-subagent-'||j.id
             WHERE j.session_id=?1 AND json_extract(j.spec_json,'$.child_id')=?2 AND j.state='succeeded'
             AND n.session_id=?1 AND n.kind='job.subagent' AND n.delivered_at IS NOT NULL",
            (&records.session, child),
            |row| row.get(0),
        )?;
        Ok((jobs, reports))
    });
    assert_eq!(counts.unwrap(), (1, 1), "jobs and reports of {child}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_parent_that_waits_for_its_child_gets_the_report() {
    let mut rig = begin("wait_for_child", &[]).await;
    rig.switch().await;
    rig.go_on("child_works", "");
    rig.finished().await;
    let records = rig.end();
    assert_eq!(records.history.turns(), 1);
    assert_eq!(children(&records).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn an_idle_parent_hears_once_of_its_child_in_the_background() {
    let mut rig = begin("background_child", &[]).await;
    rig.idle_after("waiting for synthetic children").await;
    rig.switch().await;
    rig.go_on("child_works", "");
    rig.finished().await;
    let records = rig.end();
    assert_eq!(records.history.turns(), 2, "one turn starts the child, one hears of its end");
    let children = children(&records);
    assert_eq!(children.len(), 1);
    assert_one_report(&records, &children[0].0);
}

/// The child does not come to the end of a step during the whole switch, so the new server takes the stream over in the
/// middle of a message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_child_in_the_middle_of_a_message_loses_no_text() {
    let mut rig = begin("talking_child", &[]).await;
    rig.idle_after("waiting for synthetic children").await;
    rig.switch().await;
    rig.go_on("child_works", "");
    rig.finished().await;
    let records = rig.end();
    assert_eq!(records.history.turns(), 2, "one turn starts the child, one hears of its end");
    let children = children(&records);
    assert_eq!(children.len(), 1);
    assert_one_report(&records, &children[0].0);
    let texts = children[0].1.all("message.finalized").into_iter().filter_map(|(_, message)| {
        let text = records.store.get_blob(message.data["content_ref"]["blake3"].as_str()?).ok()??;
        String::from_utf8(text).ok()
    });
    let texts: Vec<_> = texts.collect();
    assert_eq!(texts.join("\n").matches("thinking-part-one thinking-part-two").count(), 1, "{texts:?}");
}

/// There is no moment without a running command: the new server takes commands over that run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn three_children_that_always_run_a_command_lose_none() {
    let mut rig = begin("busy_children", &[("busy-step.cjs", include_str!("busy-step.cjs"))]).await;
    rig.idle_after("waiting for synthetic children").await;
    let log = rig.work.join("busy-steps.log");
    let steps = || fs::read_to_string(&log).unwrap_or_default();
    let running = ["start A-0-0", "start B-0-0", "end C-0-1"];
    rig.until("command of every child", async |_| running.iter().all(|step| steps().contains(step)).then_some(()))
        .await;
    rig.switch().await;
    assert!(!steps().contains("end A-0-0") && !steps().contains("end B-0-0"), "{}", steps());
    fs::write(rig.work.join("finish-busy-steps"), "").unwrap();
    rig.go_on("child_works", "");
    rig.finished().await;

    let log = steps();
    let mut steps: Vec<_> = log.lines().collect();
    steps.sort_unstable();
    steps.dedup();
    assert_eq!(steps.len(), log.lines().count(), "a command ran twice: {log}");
    let of = |what: &str| steps.iter().filter_map(|step| step.strip_prefix(what)).collect::<Vec<_>>();
    assert_eq!(of("start "), of("end "), "a command never ended: {log}");
    let records = rig.end();
    let turns = records.history.turns();
    assert!((2..=4).contains(&turns), "reports that come together share a turn: {turns}");
    let children = children(&records);
    assert_eq!(children.len(), 3);
    for (child, _) in &children {
        assert_one_report(&records, child);
    }
}
