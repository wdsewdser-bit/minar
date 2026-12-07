use harness_process::keeper::KeeperProcesses;
use super::ProcessBroker;
use harness_store::{Store, StoreConfig};
use harness_tools::{
    ChangeJournal, DaemonLogsOptions, DaemonManager,
    DaemonStartOptions, LogStream,
};
use harness_types::events::DaemonState;
use std::{
    fs,
    sync::Arc,
    time::{Duration, Instant},
};

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "daemon checkpoint timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn hot_daemon_reconnect_keeps_pid_lines_partial_utf8_and_one_completion() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let store = Store::open(StoreConfig::new(temp.path().join("database"))).unwrap();
    let (wid, sid) = ChangeJournal::new(store.clone())
        .bootstrap_default_session(&ws)
        .unwrap();
    fs::write(
        ws.join("daemon fixture.cjs"),
        r#"
const fs = require('node:fs');
const write = (fd, bs) => fs.writeSync(fd, Buffer.from(bs));
fs.appendFileSync('starts', process.pid+'\n');
write(1, Buffer.concat([Buffer.from('begin\r\n'), Buffer.from([0xe7, 0x95])]));
write(2, 'early-err\r\nunfinished-');
let advanced=false;
const timer=setInterval(()=>{
  if (!advanced && fs.existsSync('advance')) {
    write(1, Buffer.concat([Buffer.from([0x8c]), Buffer.from('\r\nafter\n')]));
    write(2, 'err\n');
    fs.writeFileSync('advanced', 'yes');
    advanced=true;
  }
  if (fs.existsSync('finish')) { clearInterval(timer); process.exitCode=3; }
},10);
"#,
    )
    .unwrap();
    let broker = Arc::new(ProcessBroker::default());
    let new_manager = || {
        let mut m = DaemonManager::new(&ws, Some(store.clone()));
        let jobs = harness_tools::JobRegistry::new(Some(store.clone()));
        jobs.attach_session(sid.clone(), None);
        jobs.set_keeper_daemons(m.set_keeper(broker.clone()));
        m.attach_session(wid.clone(), sid.clone(), None);
        (m, jobs)
    };
    let (old, old_jobs) = new_manager();
    let started = old
        .start(
            "dev",
            r#"node "daemon fixture.cjs""#,
            DaemonStartOptions::default(),
        )
        .unwrap();
    let job = started.job_id.as_deref().expect("keeper launch handle");
    assert_ne!(job, started.daemon_id.as_str());
    let old_changes = old_jobs.keeper_daemon(job).expect("original launch");
    assert_eq!(old_changes.borrow().pid, started.pid);
    until(|| old.logs("dev", Default::default()).unwrap().total_lines == 2);
    let manifest = serde_json::to_vec(&old.detach_for_handoff().unwrap()).unwrap();
    drop(old); // no child termination or completion notification during planned detach
    fs::write(ws.join("advance"), "1").unwrap();
    until(|| ws.join("advanced").exists());
    let state: harness_tools::daemon::DaemonHandoff = serde_json::from_slice(&manifest).unwrap();
    state.prepare(broker.as_ref()).unwrap();
    let (mut new, new_jobs) = new_manager();
    assert!(new_jobs.keeper_daemon(job).is_none(), "no launch before GO");
    new.attach_after_go(state).unwrap();
    assert_eq!(new_jobs.keeper_daemon(job).unwrap().borrow().pid, started.pid);
    assert_eq!(new.status("dev").unwrap().pid, started.pid);
    until(|| new.logs("dev", Default::default()).unwrap().total_lines == 5);
    let out = new.logs("dev", DaemonLogsOptions { lines: None }).unwrap();
    let lines = |stream| {
        out.lines
            .iter()
            .filter(|l| l.stream == stream)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(lines(LogStream::Stdout), ["begin", "界", "after"]);
    assert_eq!(lines(LogStream::Stderr), ["early-err", "unfinished-err"]);
    assert!(out.lines.iter().all(|line| !line.lossy));
    assert_eq!(
        out.lines.iter().map(|l| l.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(
        fs::read_to_string(ws.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // A natural exit *during* the second gap is delivered by the adopter, without demand polling.
    let second = new.detach_for_handoff().unwrap();
    drop(new);
    fs::write(ws.join("finish"), "1").unwrap();
    let value = serde_json::to_value(&second).unwrap();
    let process = value[0]["capture"]["id"].as_str().unwrap();
    until(|| !broker.status(process).unwrap().running);
    let notification_count = || {
        store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM job_notification WHERE kind='daemon'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
    };
    assert_eq!(notification_count(), 0);
    let (mut last, last_jobs) = new_manager();
    last.attach_after_go(second).unwrap();
    until(|| notification_count() == 1);
    let status = last.status("dev").unwrap();
    assert_eq!(*last_jobs.keeper_daemon(job).unwrap().borrow(), status);
    assert_eq!(
        (status.state, status.exit_code),
        (DaemonState::Failed, Some(3))
    );
    let complete = last.detach_for_handoff().unwrap();
    drop(last);
    let (mut final_manager, final_jobs) = new_manager();
    final_manager.attach_after_go(complete).unwrap();
    assert_eq!(
        final_manager.logs("dev", Default::default()).unwrap().lines,
        out.lines
    );
    assert_eq!(notification_count(), 1);
    let replacement = final_manager.start("dev", "echo new", DaemonStartOptions::default()).unwrap();
    let replacement_job = replacement.job_id.unwrap();
    assert_ne!(replacement_job, job);
    assert!(final_jobs.keeper_daemon(job).is_none(), "never follow a reused daemon name");
    assert!(final_jobs.keeper_daemon(&replacement_job).is_some());
    drop(final_manager);
    store.shutdown().unwrap();
}
