//! A call that panics while a script runs ends neither the script nor the next one.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_panics_fails_alone() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let policy = Arc::new(Mutex::new("default".to_owned()));
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::default())),
        policy.clone(),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));
    let run = |id: &str, code: &str| {
        let (runner, id, input) = (runner.clone(), CallId::new(id), json!({"code": code, "timeout_ms": 60000}));
        async move { runner.execute(id, "run_code".into(), input, CancellationToken::new()).await }
    };

    // The first write waits for the user. Until then the policy breaks, which the second one has to read.
    let code = "await h.write('a.txt', 'a'); return h.write('b.txt', 'b').catch(e => e.code);";
    let script = tokio::spawn(run("panics", code));
    let asked = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(asked) = f.events(&sid, "permission.requested").pop() {
                return asked["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let asked = asked.await.unwrap();
    let broken = policy.clone();
    let _ = std::thread::spawn(move || {
        let _held = broken.lock().unwrap();
        panic!("poison the lock");
    })
    .join();
    f.service.permissions.reply(&f.admin, &asked, PermissionDecisionKind::Once).unwrap();
    let result = script.await.unwrap();
    assert!(!result.is_error && result.output.contains(r#""value":"TOOL_PANICKED""#), "{}", result.output);
    assert!(root.join("a.txt").exists() && !root.join("b.txt").exists());

    policy.clear_poison();
    *policy.lock().unwrap() = "auto_approve".into();
    let next = run("next", "await h.write('c.txt', 'c'); return 'works';").await;
    assert!(!next.is_error && next.output.contains(r#""value":"works""#), "{}", next.output);
}
