//! Memory and order of finished jobs.

use super::*;

/// A store with the session "jobs", and a registry for its run "test".
fn jobs_of_a_run(dir: &std::path::Path) -> (Store, JobRegistry) {
    let store = Store::open(harness_store::StoreConfig::new(dir)).unwrap();
    store.write_with(|tx, _| {
            tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{}','{}','{}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES('test','jobs',1,'med','test','m','medium','succeeded','{}','{}',0);")?;
        Ok(())
    }).unwrap();
    let registry = JobRegistry::new(Some(store.clone()));
    registry.attach_session(SessionId::new("jobs"), None);
    (store, registry)
}

/// The page shows the call of a job in the background as running, and any other call without a result as interrupted.
#[test]
fn a_job_names_its_call_once_it_runs_in_the_background() {
    let temp = tempfile::tempdir().unwrap();
    let (store, registry) = jobs_of_a_run(temp.path());
    let call = CallId::new("call");
    let told = |promoted: bool| {
        let job = registry
            .register_job_with_mode(JobKind::RunCode, "script", CancelToken::new(), false, Some("test"), Some(&call))
            .unwrap();
        assert!(!promoted || registry.promote(&job).unwrap());
        registry.finish_job(&job, JobState::Succeeded, None, vec![], None);
        let events = store.list_events("jobs", 0, 100).unwrap();
        let data = events.iter().map(|event| &event.payload_json).filter(|data| data["job_id"] == json!(job));
        data.map(|data| json!([data["state"], data["call_id"]])).collect::<Vec<_>>()
    };
    assert_eq!(told(false), [json!(["running", null]), json!(["succeeded", null])]);
    assert_eq!(told(true), [json!(["running", null]), json!(["running", "call"]), json!(["succeeded", "call"])]);
}

/// This is what the end of a session does.
#[test]
fn all_jobs_that_still_run_are_cancelled_together() {
    let registry = JobRegistry::new(None);
    let tokens = [CancelToken::new(), CancelToken::new(), CancelToken::new()];
    let [done, ..] =
        tokens.each_ref().map(|token| registry.register_foreground_job(JobKind::Exec, "work", token.clone()));
    registry.finish_job(&done, JobState::Succeeded, None, vec![], None);
    registry.cancel_all();
    assert!(!registry.cancel(&done), "nothing is left of it to cancel");
    assert_eq!(tokens.map(|token| token.is_cancelled()), [false, true, true]);
}

#[test]
fn durable_job_releases_large_text_but_wait_can_reload_it() {
    let temp = tempfile::tempdir().unwrap();
    let (_store, registry) = jobs_of_a_run(temp.path());
    let execution = JobExecution::default();
    let slot = Arc::new(tokio::sync::Mutex::new(()));
    let _foreground = execution.hold_slot(slot.clone().try_lock_owned().unwrap());
    let token = CancelToken::new().with_job_execution(execution);
    let outer = registry.register_bridge_job(JobKind::RunCode, "script".into(), token.clone(), "test");
    let inner = registry.register_foreground_job(JobKind::Exec, "nested", token.nested());
    assert!(registry.blocks_handoff() && slot.try_lock().is_err());
    assert!(registry.handoff_block_reason().unwrap().contains(outer.as_str()));
    assert!(registry.promote(&outer).unwrap());
    assert!(!registry.blocks_handoff() && slot.try_lock().is_ok());
    assert!(registry.handoff_block_reason().is_none());
    assert!(registry.cancel(&outer));
    assert!(registry.blocks_handoff());
    assert!(registry.handoff_block_reason().unwrap().contains("cancelling"));
    registry.finish_job(&inner, JobState::Cancelled, None, vec![], None);
    registry.finish_job(&outer, JobState::Cancelled, None, vec![], None);
    assert!(!registry.blocks_handoff());
    assert!(registry.handoff_block_reason().is_none());
    let id = registry.register_bridge_job(JobKind::RunCode, "large output".into(), CancelToken::new(), "test");
    assert!(registry.promote(&id).unwrap());
    let output = "中".repeat(60_000);
    registry.finish_job_with_result(&id, JobState::Succeeded, None, vec![], None, Some(output.clone()), 0);
    {
        let entries = registry.jobs.lock().unwrap();
        let entry = &entries[id.as_str()];
        assert!(entry.result.is_none());
        assert!(entry.result_ref.is_some());
    }
    assert_eq!(registry.result(&id).unwrap().1.as_deref(), Some(output.as_str()));

    // After its deadline or its end nothing can be promoted, also while the worker has not yet reported a result (for
    // example while a child process tree is cleaning up).
    for (left, ended) in [(Duration::ZERO, false), (Duration::from_secs(60), true)] {
        let cancel = CancelToken::new().with_job_execution(JobExecution::default());
        let late = registry.register_bridge_job(JobKind::RunCode, "late".into(), cancel.clone(), "test");
        let running = (!ended).then_some(cancel.start_job_execution(Instant::now() + left));
        assert!(!registry.promote(&late).unwrap());
        drop(running);
        registry.finish_job(&late, JobState::TimedOut, None, vec![], None);
        assert!(!registry.promote(&late).unwrap());
        assert!(registry.get(&late).is_none());
    }

    // Promotion wins before successful completion; a later foreground interrupt
    // or a repeated terminal callback must not alter that result.
    let cancel = CancelToken::new();
    let raced = registry.register_bridge_job(JobKind::RunCode, "promote first".into(), cancel.clone(), "test");
    assert!(registry.promote(&raced).unwrap());
    registry.cancel_if_foreground(&raced);
    assert!(!cancel.is_cancelled());
    registry.finish_job(&raced, JobState::Succeeded, None, vec![], None);
    registry.finish_job(&raced, JobState::Cancelled, None, vec![], None);
    assert_eq!(registry.get(&raced).unwrap().state, JobState::Succeeded);
}

#[test]
fn a_hook_goes_away_with_its_own_guard_only() {
    let (token, ran) = (CancelToken::new(), Arc::new(Mutex::new(Vec::new())));
    let hook = |name: &'static str| {
        let ran = Arc::clone(&ran);
        move || ran.lock().unwrap().push(name)
    };
    let gone = token.on_cancel(hook("gone"));
    let _kept = token.on_cancel(hook("kept"));
    drop(gone);
    token.cancel();
    let _late = token.on_cancel(hook("late"));
    assert_eq!(*ran.lock().unwrap(), ["kept", "late"]);
}

#[test]
fn terminal_lru_evicts_all_finished_jobs_while_preserving_running_and_mru() {
    let registry = JobRegistry::new(None);
    let running_fg = registry.register_foreground_job(JobKind::Exec, "running-fg", CancelToken::new());
    let running_bg = registry.register_job(JobKind::Exec, "running-bg", CancelToken::new());

    let mut finished = Vec::new();
    for i in 0..(TERMINAL_BRIDGE_CACHE_LIMIT + 30) {
        let id = if i % 2 == 0 {
            registry.register_foreground_job(JobKind::Exec, format!("fg-{i}"), CancelToken::new())
        } else {
            registry.register_job(JobKind::Exec, format!("bg-{i}"), CancelToken::new())
        };
        registry.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
        // Touch job #0 right before the limit overflows so it moves to MRU and survives eviction.
        if i == TERMINAL_BRIDGE_CACHE_LIMIT - 1 {
            assert!(registry.get(&finished[0]).is_some());
        }
        finished.push(id);
    }

    assert_eq!(
        registry.list().len(),
        TERMINAL_BRIDGE_CACHE_LIMIT + 2,
        "all terminal jobs must be bounded by LRU limit while active running jobs remain"
    );
    assert!(registry.get(&running_fg).is_some());
    assert!(registry.get(&running_bg).is_some());
    assert!(registry.get(&finished[0]).is_some(), "recently accessed job #0 should survive LRU eviction");
    assert!(registry.get(&finished[1]).is_none(), "oldest untouched job #1 must be evicted");
    assert!(registry.get(&finished[2]).is_none(), "oldest untouched job #2 must be evicted");
    assert!(registry.get(finished.last().unwrap()).is_some(), "newest finished job must remain");
}
