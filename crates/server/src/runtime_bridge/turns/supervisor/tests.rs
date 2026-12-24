use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_epilogue_reports_active_api_actor_before_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("not invoked".into()) }));
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "running".into() }]);
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "hot-running",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"hold this step"}]
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.model.started_requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(f.service.hot_user_epilogue_unsettled(&[]));
    let text = f.service.transient_hot_blocker(&[]).await.unwrap().unwrap();
    gate.notify_one();
    assert!(
        text.contains(&format!("session_id={sid}"))
            && text.contains("state=Running")
            && text.contains("provider_id=test")
            && text.contains("waiting_for=turn completion"),
        "{text}"
    );
    f.finalized(&sid).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.service.hot_user_epilogue_unsettled(&[]) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_epilogue_retains_admission_features_and_blocks_until_finished() {
    let f = Fixture::new();
    let sid = f.create();
    let input = "synthetic-input".to_owned();
    let key = (sid.clone(), input.clone());
    let recipe = Arc::new(UserEpilogue {
        input_id: input.clone(),
        features: HarnessFeatures::ultra_saver(),
        prefetch_mode: "off".into(),
        slices: vec![],
        agent: None,
    });
    f.service
        .hot_user_turns
        .lock()
        .unwrap()
        .insert(key.clone(), TrackedUserTurn { user: recipe.clone(), waiting_for: ACTOR_REPLY });
    let guard = UserSupervisorGuard(&f.service, key);
    let live = vec![(sid.clone(), "synthetic-run".to_owned())];
    assert!(!f.service.hot_user_epilogue_unsettled(&live));
    assert!(f.service.hot_user_epilogue(&sid, "synthetic-run", Some("unrelated-wake")).is_err());
    f.service.store.enqueue_job_notification("job-wake", &sid, "job.bridge", "{}", 1).unwrap();
    let wake = f.service.hot_user_epilogue(&sid, "synthetic-run", Some("jinp_job-wake")).unwrap();
    assert_eq!(wake.user.input_id, "jinp_job-wake");
    assert!(f.service.hot_user_epilogue(&sid, "synthetic-run", Some("jinp_missing")).is_err());
    let saved = f.service.hot_user_epilogue(&sid, "synthetic-run", Some(&input)).unwrap();
    let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    let restored = f.service.restore_user_epilogue(&sid, "synthetic-run", saved).unwrap();
    assert_eq!(restored.input_id, input);
    assert_eq!(restored.features, recipe.features);
    // SDK leaves the live list before terminal writes / the automatic handoff delay finish.
    assert!(f.service.hot_user_epilogue_unsettled(&[]));
    guard.waiting_for("quota_write");
    // A later live run with the same session id cannot take over a previous write.
    let text = f.service.transient_hot_blocker(&live).await.unwrap().unwrap();
    assert!(text.contains(&format!("session_id={sid}")) && text.contains("waiting_for=quota_write"), "{text}");
    drop(guard);
    assert!(!f.service.hot_user_epilogue_unsettled(&[]));
}
