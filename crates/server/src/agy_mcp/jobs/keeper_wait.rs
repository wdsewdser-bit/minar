//! Wait on an existing P1d keeper launch. No command execution, worker promotion, or polling.
use super::*;
use harness_tools::{jobs::KeeperJobWait, DaemonStatus};
use harness_types::events::DaemonState;

fn model_result(id: &str, daemon: &str, state: &str, exit: Option<i32>) -> Value {
    json!({"job":{"kind":"daemon","job_id":id,"daemon_id":daemon,"state":state,"exit_code":exit},"output":null})
}

fn result(status: &DaemonStatus) -> Value {
    let state = match status.state {
        DaemonState::Running => "running",
        DaemonState::Failed => "failed",
        DaemonState::Stopped if status.exit_code == Some(0) => "succeeded",
        DaemonState::Stopped => "stopped",
    };
    model_result(
        status.job_id.as_deref().expect("keeper launch"),
        status.daemon_id.as_str(),
        state,
        status.exit_code,
    )
}

// A same-named daemon may already have been relaunched. Natural exit notifications are
// keyed by the original keeper launch ID, not the name; never follow the replacement.
fn prior_exit(store: Option<&harness_store::Store>, sid: &str, id: &str) -> Option<Value> {
    let payload = store?.read_with(|db| {
        let mut query = db.prepare("SELECT payload FROM job_notification WHERE id=?1 AND session_id=?2 AND kind='daemon'")?;
        let mut rows = query.query((id, sid))?;
        Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
    }).ok()??;
    let p: Value = serde_json::from_str(&payload).ok()?;
    Some(model_result(
        id,
        p["daemon_id"].as_str()?,
        p["status"].as_str()?,
        p["exit_code"].as_i64().and_then(|n| n.try_into().ok()),
    ))
}

pub(super) async fn control(
    store: Option<&harness_store::Store>,
    sid: &str,
    jobs: &JobRegistry,
    args: &Value,
    cancel: CancellationToken,
    input: Option<&harness_runtime::TurnInputControl>,
    call: Option<&CallId>,
) -> ToolExecResult {
    let id = args["job_id"].as_str().expect("verified job ID");
    if !jobs.owns_session(sid) {
        return failure("Unknown keeper job in this session");
    }
    if args["action"] == "cancel" {
        return failure("Use h.daemon_stop with the daemon name to stop its process");
    }
    let terminal_read = || mark_result_read(store, sid, id, "daemon");
    let (saved, _restored) = call
        .and_then(|c| jobs.claim_restored_keeper_wait(c))
        .unzip();
    if let Some(s) = saved.as_ref().and_then(|w| w.finished.as_ref()) {
        terminal_read();
        return ToolExecResult::ok_readonly(result(s).to_string());
    }
    let Some(changes) = jobs.keeper_daemon(id) else {
        return match prior_exit(store, sid, id) {
            Some(value) => {
                terminal_read();
                ToolExecResult::ok_readonly(value.to_string())
            }
            None => failure("Unknown or no longer retained keeper launch in this session"),
        };
    };
    let wait = saved.unwrap_or_else(|| KeeperJobWait {
        job_id: id.to_owned(),
        deadline_ms: Some(crate::auth::now_ms() + args["wait_ms"].as_i64().unwrap_or(super::DEFAULT_JOB_WAIT_MS as i64)),
        finished: None,
    });
    observe(
        jobs,
        changes,
        wait,
        args["action"] == "status",
        cancel,
        input,
        call,
        terminal_read,
    )
    .await
}

async fn observe(
    jobs: &JobRegistry,
    mut changes: tokio::sync::watch::Receiver<DaemonStatus>,
    wait: KeeperJobWait,
    status_only: bool,
    cancel: CancellationToken,
    input: Option<&harness_runtime::TurnInputControl>,
    call: Option<&CallId>,
    terminal_read: impl Fn(),
) -> ToolExecResult {
    let reply = |status: &DaemonStatus| {
        if status.state != DaemonState::Running {
            terminal_read();
        }
        ToolExecResult::ok_readonly(result(status).to_string())
    };
    if status_only || changes.borrow().state != DaemonState::Running {
        return reply(&changes.borrow());
    }
    let at = wait
        .deadline_ms
        .map(|at| Duration::from_millis((at - crate::auth::now_ms()).max(0) as u64));
    // A top-level callback becomes transferable only *after* the original session-owned
    // launch has been located and its watch subscribed. Dropping this wait never stops it.
    let _watch = call.map(|call| jobs.track_keeper_wait(call, wait, &changes));
    let mut inputs = input.map(|i| i.subscribe());
    let steer = async {
        if let Some(rx) = inputs.as_mut() {
            loop {
                if rx.borrow_and_update().steer {
                    return;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        std::future::pending().await
    };
    let deadline = async {
        match at {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(steer, deadline);
    let flag = tokio::select! {
        biased;
        _ = cancel.cancelled() => return failure("Turn cancelled"),
        terminal = changes.wait_for(|v| v.state != DaemonState::Running) => {
            return match terminal {
                Ok(status) => reply(&status),
                Err(_) => failure("Keeper launch no longer retained"),
            };
        },
        _ = jobs.hot_drain_started() => "hot_update",
        _ = &mut steer => "wait_interrupted",
        _ = &mut deadline => "wait_timed_out",
    };
    let s = changes.borrow();
    if s.state != DaemonState::Running {
        return reply(&s);
    }
    let mut value = result(&s);
    value[flag] = json!(true);
    if flag == "hot_update" {
        value["wait_interrupted"] = json!(true);
        value["reason"] = json!(super::HOT_UPDATE_REASON);
    }
    ToolExecResult::ok_readonly(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(job: &str, state: DaemonState, exit_code: Option<i32>) -> DaemonStatus {
        DaemonStatus {
            daemon_id: harness_types::DaemonId::new("build"),
            cmd: "fixture".into(),
            job_id: Some(job.into()),
            state,
            pid: None,
            port: None,
            exit_code,
            cleanup_incomplete: false,
            warnings: Vec::new(),
            started_at_ms: 1,
            stopped_at_ms: None,
        }
    }

    #[tokio::test]
    async fn hot_keeper_job_budget_is_not_reset_and_terminal_wins_over_the_timer() {
        let id = "notif-daemon-fixture";
        let (tx, rx) = tokio::sync::watch::channel(status(id, DaemonState::Running, None));
        let jobs = JobRegistry::default();
        let call = CallId::new("adapter-call");
        // While the waiter was detached its original deadline elapsed.
        let wait = KeeperJobWait {
            job_id: id.into(),
            deadline_ms: Some(1),
            finished: None,
        };
        let original = jobs.track_keeper_wait(&call, wait, &rx);
        let before = jobs.hot_keeper_wait(&call).unwrap();
        assert_eq!(before.deadline_ms, Some(1));
        drop(original);
        jobs.restore_keeper_wait(&call, before);
        let (saved, _restored) = jobs.claim_restored_keeper_wait(&call).unwrap();
        let timeout = observe(
            &jobs,
            rx.clone(),
            saved.clone(),
            false,
            CancellationToken::new(),
            None,
            Some(&call),
            || {},
        )
        .await;
        let timed: Value = serde_json::from_str(&timeout.output).unwrap();
        assert_eq!(timed["wait_timed_out"], true);
        assert_eq!(timed["job"]["state"], "running");
        assert!(jobs.hot_keeper_wait(&call).is_none());
        // Terminal results already available on reattachment beat a timed out wait.
        tx.send_replace(status(id, DaemonState::Failed, Some(9)));
        let done = observe(
            &jobs,
            rx,
            saved,
            false,
            CancellationToken::new(),
            None,
            None,
            || {},
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&done.output).unwrap(),
            model_result(id, "build", "failed", Some(9))
        );
    }

    #[tokio::test]
    async fn hot_keeper_job_restart_looks_up_original_launch_and_session_only() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            harness_store::Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
        let ws = temp.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let (_, sid) = harness_tools::ChangeJournal::new(store.clone())
            .bootstrap_default_session(&ws)
            .unwrap();
        for (id, code) in [("notif-daemon-first", 3), ("notif-daemon-second", 8)] {
            store
                .enqueue_job_notification(
                    id,
                    sid.as_str(),
                    "daemon",
                    &json!({"daemon_id":"build","status":"failed","exit_code":code}).to_string(),
                    2,
                )
                .unwrap();
        }
        let id = "notif-daemon-first";
        assert_eq!(
            prior_exit(Some(&store), sid.as_str(), id),
            Some(result(&status(id, DaemonState::Failed, Some(3))))
        );
        assert_eq!(prior_exit(Some(&store), "another-session", id), None);
        let jobs = JobRegistry::default();
        jobs.attach_session(sid.clone(), None);
        let call = CallId::new("retry");
        jobs.restore_keeper_wait(&call, KeeperJobWait {
            job_id: id.into(), deadline_ms: Some(1), finished: None,
        });
        let done = control(
            Some(&store), sid.as_str(), &jobs, &json!({"job_id":id,"action":"wait","wait_ms":1}),
            CancellationToken::new(), None, Some(&call),
        ).await;
        assert_eq!(serde_json::from_str::<Value>(&done.output).unwrap()["job"]["exit_code"], 3);
        let was_read = |id| {
            let row = store.get_job_notification(id).unwrap().unwrap();
            serde_json::from_str::<Value>(&row.payload).unwrap()["result_read"] == true
        };
        assert!(was_read(id));
        assert!(!was_read("notif-daemon-second"));
        assert!(jobs.hot_keeper_wait(&call).is_none());
        store.shutdown().unwrap();
    }
}
