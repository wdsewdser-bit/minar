use super::*;
use crate::runtime_bridge::test_support::Fixture;

/// A card that was shown as running needs an end, or the history keeps a call that never stops.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_never_got_its_approval_ends_on_its_card() {
    let f = Fixture::new();
    let sid = f.create();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let write = json!({"path": "asked.txt", "content": "x"});
    let last_card =
        |call: &str| f.events(&sid, "tool.state").into_iter().rfind(|card| card["call_id"] == call).expect("no card");

    let stop = CancellationToken::new();
    let waiting = tokio::spawn(runner.execute(CallId::new("stopped"), "write".into(), write.clone(), stop.clone()));
    while f.events(&sid, "permission.requested").is_empty() {
        assert!(!waiting.is_finished(), "the call ended without asking");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.cancel();
    let result = waiting.await.unwrap();
    assert!(result.is_error);
    let card = last_card("stopped");
    assert_eq!((&card["state"], &card["error"]), (&json!("cancelled"), &json!(result.output)));

    let refuse = "CREATE TEMP TRIGGER refuse_request BEFORE INSERT ON event WHEN NEW.type='permission.requested' BEGIN SELECT RAISE(ABORT,'disk full'); END";
    f.service.store.write_with(move |tx, _| Ok(tx.execute_batch(refuse)?)).unwrap();
    let result = runner.execute(CallId::new("unasked"), "write".into(), write, CancellationToken::new()).await;
    assert!(result.is_error);
    let card = last_card("unasked");
    assert_eq!((&card["state"], &card["error"]), (&json!("failed"), &json!(result.output)));
    assert!(!runner.workspace_root.join("asked.txt").exists());
}

/// A model that hands in the note of an old program hears that nothing ran, not where the syntax is wrong.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_note_that_stands_for_an_old_program_is_not_run() {
    let f = Fixture::new();
    let sid = f.create();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let input = json!({"code": format!("{}\n", crate::text_picture::PROGRAM_IN_PICTURES)});
    let result = runner.execute(CallId::new("note"), "run_code".into(), input, CancellationToken::new()).await;
    assert!(result.is_error && result.output.contains(crate::text_picture::NOT_A_PROGRAM), "{}", result.output);
}

/// Runs a call up to its question, and then as a hot switch does: the old process forgets the call, the next one gets
/// the wait and the call again. Returns the next process and the call that runs there.
async fn move_while_it_asks(
    f: &Fixture,
    old: &SessionToolRunner,
    tool: &str,
    input: Value,
) -> (SessionToolRunner, tokio::task::JoinHandle<ToolExecResult>) {
    let call = CallId::new(tool);
    let asked = f.events(&old.session_id, "permission.requested").len();
    let run = |runner: &SessionToolRunner| {
        tokio::spawn(runner.execute(call.clone(), tool.into(), input.clone(), CancellationToken::new()))
    };
    let first = run(old);
    questions(f, old, asked + 1).await;
    let wait = old.hot_wait_ref(&call).unwrap_or_else(|| panic!("{tool} cannot move while it asks"));
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let mut next = old.clone();
    next.permissions = Arc::new(PermissionManager::new(f.service.dispatcher.clone()));
    next.restore_hot_wait(&call, &wait).unwrap();
    let second = run(&next);
    (next, second)
}

/// Every question so far, once there are `count` of them.
async fn questions(f: &Fixture, runner: &SessionToolRunner, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let asked = f.events(&runner.session_id, "permission.requested");
            if asked.len() >= count {
                return asked;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the user was not asked")
}

fn answer(f: &Fixture, runner: &SessionToolRunner, question: &Value, decision: PermissionDecisionKind) {
    let reply = runner.permissions.reply(&f.admin, question["permission_id"].as_str().unwrap(), decision).unwrap();
    assert_eq!(reply["status"], "applied", "{question}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_open_question_of_an_mcp_tool_moves_with_its_call() {
    let f = Fixture::new();
    let sid = f.create();
    let old = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let (next, call) = move_while_it_asks(&f, &old, "mcp__files__store", json!({"text": "x"})).await;
    let asked = questions(&f, &next, 1).await;
    answer(&f, &next, &asked[0], PermissionDecisionKind::Once);
    let result = tokio::time::timeout(Duration::from_secs(30), call).await.expect("the answer got lost").unwrap();
    // It went on to its server, which this fixture does not have.
    assert!(result.is_error && !result.output.contains("PERMISSION_DENIED"), "{}", result.output);
    assert_eq!(f.events(&sid, "permission.requested").len(), 1, "the user was asked twice");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_open_question_of_the_browser_moves_with_its_call() {
    let f = Fixture::new();
    let sid = f.create();
    let dir = tempfile::tempdir().unwrap();
    let service = harness_tools::browser::BrowserService::new(dir.path().join("profile"), Duration::from_secs(1));
    let _shutdown = browser::BrowserShutdown(service.clone());
    let mut old = (*f.service.sessions.lock().unwrap()[&sid].session_tool_runner).clone();
    old.browser = service.session(true);
    let open = |host: &str| json!({"action": "open", "url": format!("https://{host}/")});
    let input = json!({"steps": [open("one.test"), open("two.test")]});
    let (next, call) = move_while_it_asks(&f, &old, "browser", input).await;
    let asked = questions(&f, &next, 1).await;
    answer(&f, &next, &asked[0], PermissionDecisionKind::Once);
    // The first answer counts for its domain, and only the other one is still open.
    let asked = questions(&f, &next, 2).await;
    answer(&f, &next, &asked[1], PermissionDecisionKind::Reject);
    let result = tokio::time::timeout(Duration::from_secs(30), call).await.expect("the answer got lost").unwrap();
    assert!(result.is_error && result.output.contains("two.test"), "{}", result.output);
    let actions: Vec<_> =
        f.events(&sid, "permission.requested").into_iter().map(|card| card["action"].clone()).collect();
    assert_eq!(actions, ["browser:one.test", "browser:two.test"]);
}
