//! The real keeper drives OS peers over their normal stdio. A staged Node executable
//! interprets its first argument ("__keeper_brain") as the synthetic release's script.
use super::*;
use harness_process::keeper::{KeeperProcesses, ProcessOutput, SpawnProcess};
use std::{fs, process::Command as HostCommand, sync::OnceLock, time::Duration};

const PEER: &str = r#"
const fs = require('node:fs');
const path = require('node:path');
const {DatabaseSync} = require('node:sqlite');
const {createInterface} = require('node:readline');
const stage = process.cwd(), root = path.dirname(stage), label = path.basename(stage);
const scenario = fs.readFileSync(path.join(root, 'scenario'), 'utf8');
const initial = process.argv[2] === 'initial', audit = path.join(root, 'audit');
const file = path.join(root, 'proof.sqlite'), stamp = 'synthetic frozen step';
const log = phase => fs.appendFileSync(audit, label + ':' + phase + '\n');
const send = x => new Promise(resolve => process.stdout.write(JSON.stringify(x)+'\n', resolve));
const yes = phase => send({ok:true,phase});
const activeWriter = () => {
  const probe = new DatabaseSync(file);
  let busy = false;
  try { probe.exec('BEGIN IMMEDIATE; ROLLBACK'); } catch(e) {
    if (e.errcode !== 5) throw e;
    busy = true;
  } finally { probe.close(); }
  if (!busy) throw Error('standby overlapped a writerless initial release');
};
(async () => {
  let db;
  const commands = createInterface({input:process.stdin})[Symbol.asyncIterator]();
  const first = JSON.parse((await commands.next()).value);
  if (first.op !== 'start') throw Error('missing post-Job start barrier');
  if (initial && label === 'new' && scenario === 'crash_loop') { log('crash'); process.exit(3); }
  if (initial) {
    const pidFile = path.join(root, 'initial.pid');
    if (fs.existsSync(pidFile)) {
      // Even a well-formed detach acknowledgment cannot be mistaken for exit.
      const firstPid = Number(fs.readFileSync(pidFile, 'utf8'));
      try { process.kill(firstPid, 0); throw Error('previous writer process is still alive'); }
      catch (e) { if (e.code !== 'ESRCH') throw e; }
    }
    fs.writeFileSync(pidFile, String(process.pid));
    db = new DatabaseSync(file);
    db.exec('PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS proof(value TEXT); BEGIN IMMEDIATE');
    log('boot'); await yes('serving');
  } else {
    db = new DatabaseSync(file,{readOnly:true});
    db.prepare('SELECT count(*) FROM proof').get();
    if (label === 'new') activeWriter();
    log('prepared'); await yes('prepared');
  }
  for await (const raw of commands) {
    const m = JSON.parse(raw);
    switch(m.op) {
      case 'arm': log('arm'); await yes('armed'); break;
      case 'fence':
        log('fence');
        if (scenario === 'very_late' && !initial) db.exec('BEGIN IMMEDIATE');
        if (scenario === 'fence_timeout') break;
        if (scenario === 'late_fence' || scenario === 'late_fence_error') await new Promise(resolve => setTimeout(resolve, 400));
        if (scenario === 'fence_refused' || scenario === 'abort_timeout') await send({ok:false,error:'synthetic native turn still generating'});
        else if (scenario === 'late_fence_error') await send({ok:false,error:'synthetic pre-drain deadline'});
        else await send({ok:true,manifest:stamp});
        break;
      case 'abort': log('abort'); if (scenario !== 'abort_timeout') await yes('serving'); break;
      case 'validate':
        if (m.manifest !== stamp) throw Error('manifest changed before old release');
        log('validate');
        if (scenario !== 'validate_timeout') await yes('valid');
        break;
      case 'detach':
        log('detach');
        // Keep the real SQLite writer.
        if (scenario === 'detach_ack_timeout') break;
        if (scenario === 'detach_refused') { await send({ok:false,unchanged:true,error:'synthetic child stopped'}); break; }
        if (scenario === 'detach_failed') { await send({ok:false,error:'synthetic half detach'}); break; }
        db.exec('COMMIT'); db.close();
        await yes('detached');
        if (scenario === 'detach_exit_timeout') break; // Release replied, but process lives on.
        return;
      case 'attach':
        if (m.manifest !== stamp) throw Error('replayed the wrong manifest');
        db.close(); db = new DatabaseSync(file);
        // Will fail if either the old brain or the replaced candidate still owns SQLite.
        db.exec('BEGIN IMMEDIATE'); log('attached');
        if (db.prepare('SELECT count(*) AS n FROM proof').get().n !== (scenario === 'very_late' && label === 'old' ? 1 : 0))
          throw Error('fallback attempted after an irreversible GO write');
        if (label === 'new' && scenario === 'pre_go') {
          // Remain alive, holding the writer until the keeper reaps this process.
          await send({ok:false,error:'synthetic attach refusal'});
        } else await yes('ready');
        break;
      case 'go':
        db.prepare('INSERT INTO proof(value) VALUES(?)').run(label);
        db.exec('COMMIT'); log('go');
        if (scenario === 'post_go' && label === 'new') process.exit(23);
        if (scenario === 'very_late' && label === 'new') await new Promise(resolve => setTimeout(resolve, 1700));
        if (scenario === 'late_serving') await new Promise(resolve => setTimeout(resolve, 400));
        // Deadlocked after GO: never acknowledges, never answers healthz.
        if (scenario === 'go_deadlock' && label === 'new') await new Promise(() => {});
        await yes('serving'); break;
      case 'resume_native':
        if (scenario === 'late_resume' || scenario === 'missing_resume' || scenario === 'late_refuse_resume') {
          log('resume_native');
          if (scenario === 'missing_resume') break;
          await new Promise(resolve => setTimeout(resolve, scenario === 'late_refuse_resume' ? 1500 : 400));
        }
        if (scenario === 'refuse_resume' || scenario === 'late_refuse_resume') {
          if (scenario === 'refuse_resume') log('resume_native');
          await send({ok:false,error:'session actor is busy executing a turn'}); break;
        }
        await send({ok:true}); break;
      default: throw Error('unexpected keeper phase '+m.op);
    }
  }
})().then(()=>process.exit(0)).catch(async e=>{log('error:'+e.message); await send({ok:false,error:e.message}); process.exit(1)});
"#;

fn stage(root: &Path, label: &str, commit: &str, node: &Path) -> PathBuf {
    let dir = root.join(label);
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(if cfg!(windows) { "harness.exe" } else { "harness" });
    if fs::hard_link(node, &exe).is_err() {
        fs::copy(node, &exe).unwrap();
    }
    fs::write(dir.join("__keeper_brain"), PEER).unwrap();
    fs::write(
        dir.join("deploy-release.json"),
        json!({"hot_protocol":harness_server::runtime_bridge::HOT_HANDOFF_VERSION,"commit":commit}).to_string(),
    )
    .unwrap();
    dir
}

/// Windows scans a new executable on its first launch (up to tens of seconds when
/// several arrive at once), and a standard user cannot hard-link node.exe out of
/// Program Files, so copying it into every release missed the 12 s settle. Keep one
/// user-owned copy, launch it once, and let `stage` hard-link from that.
fn fixture_node() -> PathBuf {
    static NODE: OnceLock<PathBuf> = OnceLock::new();
    NODE.get_or_init(|| {
        let result = HostCommand::new("node").args(["-p", "process.execPath"]).output().unwrap();
        assert!(result.status.success());
        let installed = PathBuf::from(std::str::from_utf8(&result.stdout).unwrap().trim());
        let size = fs::metadata(&installed).unwrap().len();
        let copy = std::env::temp_dir().join(format!("harness-fixture-node-{size}.exe"));
        if !copy.exists() {
            // Publish only a finished copy. A hard link, unlike a rename, also works while
            // the scanner still has the new file open; the warm launch below checks it.
            let partial = copy.with_extension(std::process::id().to_string());
            fs::copy(&installed, &partial).unwrap();
            let _ = fs::hard_link(&partial, &copy);
            let _ = fs::remove_file(&partial);
        }
        let warm = HostCommand::new(&copy).args(["-e", "0"]).status().unwrap();
        assert!(warm.success());
        copy
    })
    .clone()
}

#[tokio::test]
async fn hot_supervisor_restarts_exited_brain_outside_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &fixture_node());
    fs::write(tmp.path().join("scenario"), "restart").unwrap();
    let manager = Manager::start(
        Launch::new("fixture", &[]).unwrap(),
        &old,
        Arc::new(StatusBook::default()),
        BridgeBroker::default(),
        ProcessBroker::default(),
    )
    .await
    .unwrap();
    let before = manager.status()["brain_pid"].clone();
    tokio::spawn(manager.clone().supervise());
    manager.active.lock().await.as_mut().unwrap().reap().await.unwrap();
    timeout(Duration::from_secs(30), async {
        loop {
            let status = manager.status();
            if status["brain_pid"].is_u64() && status["brain_pid"] != before {
                assert_eq!(status["brain_commit"], "a".repeat(40));
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    manager.active.lock().await.as_mut().unwrap().reap().await.unwrap();
}

#[tokio::test]
async fn hot_supervisor_gives_up_when_no_brain_is_left() {
    let tmp = tempfile::tempdir().unwrap();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &fixture_node());
    fs::write(tmp.path().join("scenario"), "restart").unwrap();
    let launch = Launch::new("fixture", &[]).unwrap();
    let (book, bridges, processes) = (Arc::default(), BridgeBroker::default(), ProcessBroker::default());
    let manager = Manager::start(launch, &old, book, bridges, processes).await.unwrap();
    // The end of its control channel is enough for the brain to stop.
    manager.stop().await;
    assert!(manager.active.lock().await.is_none());
    let reason = timeout(Duration::from_secs(30), manager.clone().supervise()).await.unwrap();
    assert!(reason.contains("cold deployment required"), "{reason}");
}

#[tokio::test]
async fn hot_managed_late_arm_send_drains_and_disarms_once() {
    let tmp = tempfile::tempdir().unwrap();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &fixture_node());
    let new = stage(tmp.path(), "new", &"b".repeat(40), &fixture_node());
    fs::write(tmp.path().join("scenario"), "arm_timeout").unwrap();
    let book = Arc::new(StatusBook::default());
    let mut manager = Manager::start(
        Launch::new("fixture", &[]).unwrap(),
        &old,
        book.clone(),
        BridgeBroker::default(),
        ProcessBroker::default(),
    )
    .await
    .unwrap();
    Arc::get_mut(&mut manager).unwrap().cutover_timeouts.arm = Duration::from_millis(50);
    let input = manager.active.lock().await.as_ref().unwrap().input.clone();
    let blocked = input.lock().await;
    let err = manager.queue(&new, Some("owner".into())).await.unwrap_err();
    assert_eq!(err, "arm send deadline");
    assert_eq!(book.status(1), Some(DeployStatus::NotSwitched { reason: err }));
    assert!(manager.queue(&new, None).await.unwrap_err().contains("unresolved"));
    drop(blocked);
    timeout(Duration::from_secs(30), async {
        while manager.active.lock().await.as_ref().unwrap().control_uncertain {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let audit = fs::read_to_string(tmp.path().join("audit")).unwrap();
    assert_eq!(audit.lines().collect::<Vec<_>>(), ["old:boot", "old:arm", "old:abort"]);
    manager.queue(&new, None).await.unwrap();
    let mut slot = manager.active.lock().await;
    assert_eq!(book.status(2), Some(DeployStatus::Switched));
    slot.as_mut().unwrap().reap().await.unwrap();
}

#[tokio::test]
async fn hot_managed_missing_abort_ack_triggers_cold_recovery() {
    let (status, phases, writes) = exercise("abort_timeout", None).await;
    assert!(
        matches!(status, DeployStatus::RecoveryFailed { ref reason }
        if reason.contains("old abort acknowledgement deadline")),
        "{status:?}"
    );
    assert_eq!(phases, ["old:boot", "new:prepared", "old:fence", "old:abort", "old:boot"]);
    assert!(writes.is_empty());
}

#[tokio::test]
async fn hot_late_confirmation_allows_next_deployment() {
    let tmp = tempfile::tempdir().unwrap();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &fixture_node());
    let new = stage(tmp.path(), "new", &"b".repeat(40), &fixture_node());
    fs::write(tmp.path().join("scenario"), "very_late").unwrap();
    let book = Arc::new(StatusBook::default());
    let mut manager = Manager::start(
        Launch::new("fixture", &[]).unwrap(),
        &old,
        book.clone(),
        BridgeBroker::default(),
        ProcessBroker::default(),
    )
    .await
    .unwrap();
    let limits = &mut Arc::get_mut(&mut manager).unwrap().cutover_timeouts;
    limits.confirmation = Duration::from_millis(100);
    limits.grace = Duration::from_millis(100);
    tokio::spawn(manager.clone().supervise());
    manager.queue(&new, None).await.unwrap();
    timeout(Duration::from_secs(30), async {
        assert!(switched_late(&book, 1).await);
        manager.queue(&old, None).await.unwrap();
        // This brain answers at once, but on a busy machine that can be late for these limits as well.
        switched_late(&book, 2).await;
        manager.active.lock().await.as_mut().unwrap().reap().await.unwrap();
    })
    .await
    .unwrap();
}

/// Waits until deployment `id` has switched. True if its confirmation came late.
async fn switched_late(book: &StatusBook, id: u64) -> bool {
    let mut late = false;
    loop {
        match book.status(id) {
            Some(DeployStatus::CommittedUnconfirmed { .. }) => late = true,
            Some(DeployStatus::Switched) => return late,
            _ => (),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[path = "../../tests/it/support/free_port.rs"]
mod free_port;

/// Nothing listens: connections are refused, like a brain that never bound its port.
fn dead_port() -> u16 {
    free_port::free_port()
}

/// A listener that really answers /healthz with 200.
async fn serve_healthz() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf).await;
                let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
            });
        }
    });
    port
}

async fn exercise(requested: &str, deployer: Option<&str>) -> (DeployStatus, Vec<String>, Vec<String>) {
    // "<scenario>_healthz" runs the same fixture behaviour with a real answering listener.
    let scenario = requested.trim_end_matches("_healthz");
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture_node();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &node);
    let new = stage(tmp.path(), "new", &"b".repeat(40), &node);
    fs::write(tmp.path().join("scenario"), scenario).unwrap();
    let book = Arc::new(StatusBook::default());
    let endpoint = "/unused-fixture-ipc";
    let state_path = tmp.path().join("deploy-state-18899.json");
    let cold = json!({
        "current": {
            "commit": "a".repeat(40), "release": old,
            "arguments": format!(r#"serve --port 18899 --data-dir "data with space" --web-dist "{}" --no-open --lan-address "none""#, old.join("web/dist").display())
        },
        "previous": null, "changed_at":"fixture", "process_id": 42,
        "keeper": {"id":std::process::id(), "endpoint":endpoint, "ticks":1}
    });
    let read_state = || serde_json::from_slice::<Value>(&fs::read(&state_path).unwrap()).unwrap();
    fs::write(&state_path, cold.to_string()).unwrap();
    let mut launch_args = vec!["--deploy-state".into(), state_path.display().to_string()];
    if scenario == "go_deadlock" || requested.ends_with("_healthz") {
        let port = if requested.ends_with("_healthz") { serve_healthz().await } else { dead_port() };
        launch_args.extend(["--port".into(), port.to_string()]);
    }
    let launch = Launch::new(endpoint, &launch_args).unwrap();
    let processes = ProcessBroker::default();
    // Stands in for a keeper-owned browser or daemon that outlives its brain.
    processes
        .spawn(SpawnProcess {
            id: "browser".into(),
            program: node.clone(),
            args: vec!["-e".into(), "setInterval(()=>{},1000)".into()],
            windows_raw_arg: None,
            cwd: None,
            env: Vec::new(),
            output: ProcessOutput::Capture,
        })
        .unwrap();
    let mut manager =
        Manager::start(launch, &old, book.clone(), BridgeBroker::default(), processes.clone()).await.unwrap();
    let deadlines = &mut Arc::get_mut(&mut manager).unwrap().cutover_timeouts;
    match scenario {
        "abort_timeout" => deadlines.abort_grace = Duration::from_millis(100),
        "late_fence" | "late_fence_error" | "fence_timeout" => deadlines.fence = Duration::from_millis(150),
        "go_deadlock" => {
            deadlines.confirmation = Duration::from_millis(150);
            deadlines.grace = Duration::from_millis(300);
            deadlines.health_grace = Duration::from_secs(1);
        }
        "late_serving" | "late_resume" | "missing_resume" | "late_refuse_resume" => {
            // The keeper waits this long, and then the grace, for both answers together. Where only the second one is
            // missing, the first one has to come in time on a busy machine too.
            deadlines.confirmation =
                if scenario == "missing_resume" { Duration::from_secs(5) } else { Duration::from_millis(150) };
            deadlines.grace = if scenario == "missing_resume" || scenario == "late_refuse_resume" {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(5)
            };
        }
        "validate_timeout" => deadlines.validate = Duration::from_secs(1),
        "detach_ack_timeout" | "detach_exit_timeout" => deadlines.detach = Duration::from_secs(1),
        _ => (),
    }
    assert_eq!(read_state(), cold, "cold boot is not a keeper state write");
    assert_eq!(manager.status()["keeper_writes_deploy_state"], true);
    let original_pid = manager.status()["brain_pid"].as_u64().unwrap();
    let queued = manager.queue(&new, deployer.map(str::to_owned)).await.unwrap();
    assert_eq!(queued["status"], "queued");
    let id = queued["deploy_id"].as_u64().unwrap();
    let mut slot =
        timeout(Duration::from_secs(30), manager.active.lock()).await.expect("managed deployment did not settle");
    let terminal = book.status(id).unwrap();
    let saved = read_state();
    if scenario == "refuse_resume" {
        // The refusal was read: nothing outstanding, so the keeper must not lock.
        assert!(slot.as_ref().is_some_and(|p| !p.control_uncertain));
    } else if scenario == "late_refuse_resume" {
        assert!(slot.as_ref().is_some_and(|p| p.control_uncertain));
        drop(slot);
        timeout(Duration::from_secs(30), async {
            while manager.active.lock().await.as_ref().unwrap().control_uncertain {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("consumed late refusal left the keeper locked");
        slot = manager.active.lock().await;
    } else if scenario == "missing_resume" {
        assert!(slot.as_ref().is_some_and(|p| p.control_uncertain));
        assert_eq!(saved["current"]["commit"], manager.status()["brain_commit"]);
        assert_eq!(saved["process_id"], manager.status()["brain_pid"]);
        assert_ne!(saved["process_id"], original_pid);
    } else if terminal == DeployStatus::Switched {
        let status = manager.status();
        assert_eq!(saved["current"]["commit"], status["brain_commit"]);
        assert_eq!(saved["current"]["release"], status["brain_release"]);
        assert_eq!(saved["current"]["working_dir"], status["brain_release"]);
        let release = Path::new(saved["current"]["release"].as_str().unwrap());
        assert_eq!(
            Path::new(saved["current"]["exe"].as_str().unwrap()),
            release.join(if cfg!(windows) { "harness.exe" } else { "harness" })
        );
        assert_eq!(
            saved["current"]["arguments"],
            format!(
                r#"serve --port 18899 --data-dir "data with space" --web-dist "{}" --no-open --lan-address "none""#,
                release.join("web").join("dist").display()
            )
        );
        assert_eq!(saved["previous"]["commit"], status["previous_brain_commit"]);
        assert_eq!(saved["previous"]["release"], status["previous_brain_release"]);
        assert_eq!(saved["process_id"], status["brain_pid"]);
        assert_eq!(saved["keeper"], cold["keeper"]);
        assert_ne!(saved["changed_at"], cold["changed_at"]);
    } else {
        assert_eq!(saved, cold, "an unsuccessful switch must not replace the recorded release");
    }
    let kept = processes.status("browser");
    if matches!(terminal, DeployStatus::RecoveryFailed { .. } | DeployStatus::RolledBack { .. }) {
        assert!(kept.is_err(), "a cold-started brain must not inherit keeper processes");
        let status = manager.status();
        assert!(slot.is_some() && status["brain_pid"].is_u64(), "{status}");
        assert_ne!(status["brain_pid"], original_pid, "{status}");
        assert_eq!(status["brain_commit"], "a".repeat(40));
        assert!(status["previous_brain_commit"].is_null(), "{status}");
    } else {
        assert!(kept.unwrap().running, "a settled hot switch keeps keeper processes");
        if matches!(
            scenario,
            "validate_timeout" | "fence_timeout" | "late_fence" | "late_fence_error" | "detach_refused"
        ) {
            assert_eq!(manager.status()["brain_pid"], original_pid);
        }
    }
    let phases = fs::read_to_string(tmp.path().join("audit")).unwrap();
    let phases: Vec<_> = phases.lines().map(str::to_owned).collect();
    // Reap the remaining successfully serving fixture as the keeper would on shutdown.
    if let Some(mut p) = slot.take() {
        p.reap().await.unwrap();
    }
    drop(slot);
    let rows = HostCommand::new(&node)
        .args([
            "-e",
            r#"
const db = new (require('node:sqlite').DatabaseSync)(process.argv[1],{readOnly:true});
console.log(JSON.stringify(db.prepare('SELECT value FROM proof ORDER BY rowid').all().map(r=>r.value)));db.close();
"#,
        ])
        .arg(tmp.path().join("proof.sqlite"))
        .output()
        .unwrap();
    assert!(rows.status.success(), "{:?}", rows.stderr);
    (terminal, phases, serde_json::from_slice(&rows.stdout).unwrap())
}

#[tokio::test]
async fn hot_managed_pre_go_fault_reaps_candidate_before_old_writer_reattaches_once() {
    let (status, phases, writes) = exercise("pre_go", Some("synthetic-deployer")).await;
    assert!(
        matches!(status,DeployStatus::NotSwitched{ref reason} if reason.contains("synthetic attach refusal")),
        "{status:?}: {phases:?}"
    );
    assert_eq!(
        phases,
        [
            "old:boot",
            "old:arm",
            "new:prepared",
            "old:fence",
            "new:validate",
            "old:detach",
            "new:attached",
            "old:prepared",
            "old:attached",
            "old:go"
        ]
    );
    assert_eq!(writes, ["old"]);
}

#[tokio::test]
async fn hot_managed_post_go_exit_restarts_old_cold_without_replaying_the_manifest() {
    let (status, phases, writes) = exercise("post_go", Some("synthetic-deployer")).await;
    assert!(matches!(status, DeployStatus::RecoveryFailed { .. }), "{status:?}: {phases:?}");
    assert_eq!(
        phases,
        [
            "old:boot",
            "old:arm",
            "new:prepared",
            "old:fence",
            "new:validate",
            "old:detach",
            "new:attached",
            "new:go",
            "old:boot"
        ]
    );
    assert_eq!(writes, ["new"]);
}

#[tokio::test]
async fn hot_managed_fence_refusal_unparks_armed_original_writer_once() {
    let (status, phases, writes) = exercise("fence_refused", Some("synthetic-deployer")).await;
    assert!(
        matches!(status,DeployStatus::NotSwitched{ref reason} if reason.contains("native turn")),
        "{status:?}: {phases:?}"
    );
    assert_eq!(phases, ["old:boot", "old:arm", "new:prepared", "old:fence", "old:abort"]);
    assert!(writes.is_empty());
}

#[tokio::test]
async fn hot_managed_validate_timeout_resumes_the_same_old_brain() {
    let (status, phases, writes) = exercise("validate_timeout", Some("synthetic-deployer")).await;
    assert_eq!(status, DeployStatus::NotSwitched { reason: "candidate validate deadline".into() });
    assert_eq!(phases, ["old:boot", "old:arm", "new:prepared", "old:fence", "new:validate", "old:abort",]);
    assert!(writes.is_empty());
}

#[tokio::test]
async fn hot_managed_detach_deadline_requires_confirmed_old_exit_before_cold_recovery() {
    for (scenario, expected_deadline) in [
        ("detach_ack_timeout", "old detach acknowledgement deadline"),
        ("detach_exit_timeout", "old exit after detach deadline"),
    ] {
        let (status, phases, writes) = exercise(scenario, None).await;
        assert_eq!(
            status,
            DeployStatus::RecoveryFailed {
                reason: format!("{expected_deadline}; old brain no longer confirmed serving"),
            },
            "{scenario}"
        );
        assert_eq!(
            phases,
            ["old:boot", "new:prepared", "old:fence", "new:validate", "old:detach", "old:boot"],
            "{scenario}"
        );
        assert!(writes.is_empty(), "{scenario}: the manifest must not be replayed");
    }
}

/// The old brain checked its turns and gave nothing up: abort it back into service.
#[tokio::test]
async fn hot_managed_detach_refusal_keeps_the_same_old_brain() {
    let (status, phases, writes) = exercise("detach_refused", Some("synthetic-deployer")).await;
    assert_eq!(status, DeployStatus::NotSwitched { reason: "synthetic child stopped".into() });
    assert_eq!(phases, ["old:boot", "old:arm", "new:prepared", "old:fence", "new:validate", "old:detach", "old:abort"]);
    assert!(writes.is_empty());
}

/// A refusal without the marker may have given up some turns, so only a restart is safe.
#[tokio::test]
async fn hot_managed_unmarked_detach_failure_restarts_the_old_release() {
    let (status, phases, writes) = exercise("detach_failed", None).await;
    assert_eq!(
        status,
        DeployStatus::RecoveryFailed { reason: "synthetic half detach; old brain no longer confirmed serving".into() }
    );
    assert_eq!(phases, ["old:boot", "new:prepared", "old:fence", "new:validate", "old:detach", "old:boot"]);
    assert!(writes.is_empty());
}

#[tokio::test]
async fn hot_managed_keeper_records_both_model_and_external_switches() {
    for deployer in [None, Some("synthetic-deployer")] {
        let (status, _, writes) = exercise("success", deployer).await;
        assert_eq!(status, DeployStatus::Switched);
        assert_eq!(writes, ["new"]);
    }
}

#[tokio::test]
async fn hot_managed_missing_or_late_fence_still_waits_for_abort() {
    for scenario in ["fence_timeout", "late_fence", "late_fence_error"] {
        let (status, phases, writes) = exercise(scenario, None).await;
        assert_eq!(status, DeployStatus::NotSwitched { reason: "old fence acknowledgement deadline".into() });
        assert_eq!(phases, ["old:boot", "new:prepared", "old:fence", "old:abort"]);
        assert!(writes.is_empty());
    }
}

#[tokio::test]
async fn hot_managed_late_acknowledgements_preserve_the_committed_writer() {
    for scenario in ["late_serving", "late_resume", "missing_resume", "refuse_resume", "late_refuse_resume"] {
        let (status, phases, writes) = exercise(scenario, None).await;
        if scenario == "missing_resume" || scenario == "refuse_resume" || scenario == "late_refuse_resume" {
            assert!(matches!(status, DeployStatus::CommittedUnconfirmed { .. }));
        } else {
            assert_eq!(status, DeployStatus::Switched);
        }
        assert_eq!(phases.iter().filter(|s| *s == "old:boot").count(), 1);
        assert_eq!(phases.iter().filter(|s| *s == "new:go").count(), 1);
        if scenario != "late_serving" {
            assert_eq!(phases.iter().filter(|s| *s == "new:resume_native").count(), 1);
        }
        assert_eq!(writes, ["new"]);
    }
}

#[tokio::test]
async fn hot_managed_unresponsive_new_brain_after_go_rolls_back_to_the_old_release() {
    let (status, phases, writes) = exercise("go_deadlock", Some("synthetic-deployer")).await;
    assert!(
        matches!(&status, DeployStatus::RolledBack { reason } if reason.contains("healthz")),
        "{status:?}: {phases:?}"
    );
    // exercise() already asserts: the old release is serving again under a new pid, the deploy
    // state still names the old release, and the dead new brain is gone (its writer lock too,
    // or the cold old:boot below could not have taken the database).
    assert_eq!(
        phases,
        [
            "old:boot",
            "old:arm",
            "new:prepared",
            "old:fence",
            "new:validate",
            "old:detach",
            "new:attached",
            "new:go",
            "old:boot"
        ]
    );
    assert_eq!(writes, ["new"]);
}

#[tokio::test]
async fn hot_managed_unconfirmed_but_answering_healthz_is_kept_as_switched() {
    let (status, phases, writes) = exercise("missing_resume_healthz", None).await;
    assert!(matches!(status, DeployStatus::CommittedUnconfirmed { .. }), "{status:?}");
    assert_eq!(phases.iter().filter(|s| *s == "old:boot").count(), 1, "{phases:?}");
    assert_eq!(phases.iter().filter(|s| *s == "new:go").count(), 1);
    assert_eq!(writes, ["new"]);
}

#[tokio::test]
async fn hot_supervisor_abandons_a_release_that_keeps_failing_for_the_previous_one() {
    let tmp = tempfile::tempdir().unwrap();
    let old = stage(tmp.path(), "old", &"a".repeat(40), &fixture_node());
    let new = stage(tmp.path(), "new", &"b".repeat(40), &fixture_node());
    fs::write(tmp.path().join("scenario"), "crash_loop").unwrap();
    let book = Arc::new(StatusBook::default());
    let manager = Manager::start(
        Launch::new("fixture", &[]).unwrap(),
        &old,
        book.clone(),
        BridgeBroker::default(),
        ProcessBroker::default(),
    )
    .await
    .unwrap();
    tokio::spawn(manager.clone().supervise());
    // A healthy hot switch to "new" (it only crashes when cold-started), so "old" becomes previous.
    manager.queue(&new, None).await.unwrap();
    timeout(Duration::from_secs(30), async {
        while book.status(1) != Some(DeployStatus::Switched) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("hot switch did not settle");
    assert_eq!(manager.status()["previous_brain_commit"], "a".repeat(40));
    // The new brain dies; every cold restart of it crashes before serving.
    manager.active.lock().await.as_mut().unwrap().reap().await.unwrap();
    timeout(Duration::from_secs(45), async {
        loop {
            let status = manager.status();
            if status["brain_pid"].is_u64() && status["brain_commit"] == "a".repeat(40).as_str() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("previous release was not started after repeated failures");
    let audit = fs::read_to_string(tmp.path().join("audit")).unwrap();
    let crashes = audit.lines().filter(|l| *l == "new:crash").count();
    assert_eq!(crashes, RESTARTS_PER_RELEASE as usize, "{audit}");
    let status = manager.status();
    assert!(status["restart_fallback_reason"].as_str().is_some_and(|r| r.contains("consecutive restarts")), "{status}");
    assert!(status["previous_brain_commit"].is_null(), "the failed release must not stay a rollback target: {status}");
    manager.active.lock().await.as_mut().unwrap().reap().await.unwrap();
}
