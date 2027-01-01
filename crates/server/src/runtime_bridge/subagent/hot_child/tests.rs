use super::*;
use crate::runtime_bridge::test_support::Fixture;

fn admitted(f: &Fixture, parent: &str, background: bool) -> HotChild {
    let id = "synthetic-child";
    let call = "original-parent-callback";
    let job = background.then(|| subagent_background::Job {
        id: "synthetic-job".into(),
        parent: parent.into(),
        origin_run: "synthetic-parent-run".into(),
        child: id.into(),
        call: call.into(),
        team: None,
    });
    let channel = Some(harness_types::ChannelKind::ClaudeSdk);
    let settings = ChildSettings { readonly: true, max_rollovers: 2, channel };
    let mut features = HarnessFeatures::ultra_saver();
    settings.restrict(&mut features);
    let run = sessions::ChildRun {
        provider: "test",
        model: "one",
        tier: Tier::Low,
        thinking: ThinkingLevel::Medium,
        features: &features,
        limits: settings,
        job: job.clone(),
    };
    let (dispatch_seq, name) = sessions::insert_child_session(
        &f.service.dispatcher,
        parent,
        id,
        run,
        sessions::ChildSessionMeta {
            name_base: "audit",
            task_summary: "read fixture",
            brief: "read fixture",
            call_id: call,
            trigger: "manual",
            trigger_reason: None,
            readonly: true,
            automatic: false,
        },
        None,
    )
    .unwrap();
    let recipe = ActorRecipe {
        provider_id: "test".into(),
        model_id: "one".into(),
        thinking: ThinkingLevel::Medium,
        tier: Tier::Low,
        tools: settings.schema(&features),
        features,
        settings,
        window: 256000,
        fork_prefix: None,
        persistent_account: None,
        sends_whole_list: true,
        team_job: None,
        team_lead: false,
        team_resume: false,
        parent_browser_enabled: false,
        fork_catalog: None,
    };
    let terminal = Terminal {
        call_id: CallId::new(call),
        resolved_tier: Tier::Low,
        resolved_provider: Some("test".into()),
        resolved_model: Some("one".into()),
        readonly: true,
        automatic: false,
        trigger: "manual".into(),
        trigger_reason: None,
        actual_context: "fresh".into(),
        context_fallback_reason: None,
        child_name: name,
        task_summary: "read fixture".into(),
        usage_request_key: id.into(),
        dispatched_child: Some(id.into()),
        done_when: None,
    };
    HotChild {
        child_id: id.into(),
        parent_id: parent.into(),
        recipe,
        terminal,
        job: job.map(|j| (j.id, j.origin_run)),
        resident: false,
        timeout_ms: 10000,
        timeout_at: Some(auth::now_ms() + 10000),
        started_at: auth::now_ms(),
        resume_fallback_reason: None,
        partial: Default::default(),
        changes: 0,
        notification: false,
        max_output: 4096,
        dispatch_seq,
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_child_supervisor_joins_original_parent_callback_and_finishes_once() {
    let f = Fixture::new();
    let parent = f.create();
    let saved = admitted(&f, &parent, false);
    let id = saved.child_id.clone();
    let call = saved.terminal.call_id.clone();
    // Simulate keeper's opaque decode in a fresh brain. Preparation alone cannot send
    // a provider request, report a result, or run the child admission a second time.
    let prepared =
        f.service.hot_prepare_child(serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap()).unwrap();
    let runner = prepared.parent.clone();
    let wait = runner.hot_child_wait_ref(&call).expect("original callback");
    assert_eq!(wait["child_id"], id);
    runner.restore_hot_child_wait(&call, &wait).unwrap();
    let target = prepared.handle.snapshot().await.unwrap().active;
    let outcome = serde_json::from_value(json!({"run_id":"synthetic-original-run","status":"succeeded",
        "assistant_text":"verified artifact","final_assistant_text":"verified artifact","steps_executed":1,
        "effective_target":target,"post_turn_target":target,"baseline_target":target,"reverted_to_baseline":false,
        "squash_decision":{"action":"execute_squash","keep_hot_cache":false},"hot_cache_preserved":true,
        "squash_triggered":false,"applied_file_changes":1,"override_outcomes":[],"slump_escalations":[],
        "cache_downgrades":[],"warnings":[],"rejections":[],"tool_outputs":[],"events":[],"epoch_no":1}))
    .unwrap();
    let (tx, rx) = oneshot::channel();
    f.service.hot_finish_child(
        prepared,
        turns::PendingSubmission::new(f.service.pending_submissions.clone(), id.clone()),
        rx,
    );
    tx.send(Ok(outcome)).unwrap();
    let reply = runner
        .foreground_child_wait(call.clone(), json!({"task":"must never dispatch this"}), CancellationToken::new())
        .await;
    assert!(!reply.is_error, "{}", reply.output);
    assert_eq!(reply.applied_file_changes, 1);
    assert!(reply.output.contains("verified artifact"));
    assert!(reply.output.contains(&format!("[subagent_id: {id}]")));
    let done = f.events(&parent, "subagent.completed");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["call_id"], call.as_str());
    assert!(f.events(&parent, "subagent.started").is_empty());
    assert!(f.model.started_requests.lock().unwrap().is_empty());
    assert!(!runner.hot_child_replies.lock().unwrap().contains_key(call.as_str()));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_child_supervisor_expired_original_deadline_settles_same_background_job_once() {
    let f = Fixture::new();
    let parent = f.create();
    let mut saved = admitted(&f, &parent, true);
    saved.timeout_at = Some(auth::now_ms() - 1000);
    let id = saved.child_id.clone();
    let prepared = f.service.hot_prepare_child(saved).unwrap();
    let monitor = prepared.state.clone();
    let (tx, rx) = oneshot::channel();
    f.service.hot_finish_child(
        prepared,
        turns::PendingSubmission::new(f.service.pending_submissions.clone(), id.clone()),
        rx,
    );
    // The idle timeout has already expired in transit. The collector awaits the
    // actor's cancellation reply rather than inventing a fresh full timeout.
    let mut gate = monitor.phase.subscribe();
    tokio::time::timeout(Duration::from_secs(30), gate.wait_for(|p| *p == DeadlineGate::Stopping))
        .await
        .unwrap()
        .unwrap();
    tx.send(Err(RuntimeError::ActorClosed)).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !f.service.registry.subagent_runs.lock().unwrap().contains_key(&id) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let failed = f.events(&parent, "subagent.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["child_id"], id);
    assert_eq!(failed[0]["timed_out"], true);
    let (state,reports):(String,i64)=f.service.store.read_with(|db| Ok(db.query_row(
        "SELECT state,(SELECT count(*) FROM job_notification WHERE id='notif-subagent-synthetic-job') FROM job WHERE id='synthetic-job'",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?)).unwrap();
    assert_eq!(state, "failed");
    assert_eq!(reports, 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_a_version_before_1_0_began_goes_on_with_the_list_that_it_sent() {
    let f = Fixture::new();
    let parent = f.create();
    let mut saved = admitted(&f, &parent, false);
    let named = |names: &[&str]| json!({"tools": names.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()});
    let whole = named(&["run_code", "deploy_hot", "context", "ledger_append", "team"]);
    saved.recipe.fork_prefix = Some((vec!["The prompt of the parent.".into()], whole.clone()));
    let list = |recipe: &ActorRecipe| recipe.fork_prefix.as_ref().unwrap().1.clone();

    let mut of_this_version = saved.recipe.clone();
    of_this_version.keep_the_list_it_sent();
    assert_eq!(list(&of_this_version), whole);

    let mut older = serde_json::to_value(&saved).unwrap();
    older["recipe"].as_object_mut().unwrap().remove("sends_whole_list").unwrap();
    let prepared = f.service.hot_prepare_child(serde_json::from_value(older).unwrap()).unwrap();
    let mut recipe = prepared.state.saved.lock().unwrap().recipe.clone();
    let sent = named(&["run_code", "team", "context", "ledger_append"]);
    assert_eq!(list(&recipe), sent);
    // The next version finds it as this one sends it.
    recipe.keep_the_list_it_sent();
    assert_eq!(list(&recipe), sent);
}
