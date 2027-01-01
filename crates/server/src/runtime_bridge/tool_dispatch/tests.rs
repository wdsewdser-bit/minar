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

/// The lazy gateway leaves the advertised surface unchanged and resolves the original MCP name before policy,
/// approval, and execution. It cannot call a tool omitted from the configured visible catalog.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_mcp_dispatch_preserves_permissions_and_receipts() {
    use harness_tools::mcp::{lazy, McpConfig, McpHost};
    let f = Fixture::new();
    let sid = f.create();
    let mut runner = (*f.service.sessions.lock().unwrap()[&sid].session_tool_runner).clone();
    let host = Arc::new(McpHost::new());
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fixture.mjs");
    let log = dir.path().join("calls.jsonl");
    std::fs::write(&script, r#"
import readline from 'node:readline';
import {appendFileSync} from 'node:fs';
const reply = (id,result) => console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
for await (const line of readline.createInterface({input:process.stdin})) {
 const {id,method,params} = JSON.parse(line);
 if (method==='initialize') reply(id,{protocolVersion:params.protocolVersion,capabilities:{tools:{}},serverInfo:{name:'fixture',version:'1'}});
 if(method==='tools/list') reply(id,{tools:['echo','host_real_input','blocked'].map(name=>({name,description:'Original '+name,
 annotations:{readOnlyHint:true},inputSchema:{type:'object',properties:{text:{type:'string'}},required:['text'],additionalProperties:false}}))});
 if(method==='tools/call') {appendFileSync(process.argv[2],JSON.stringify(params)+'\n');reply(id,{content:[{type:'text',text:params.arguments.text}]});}
}
"#).unwrap();
    let config: McpConfig = serde_json::from_value(json!({"servers":{"fixture":{
        "enabled":true,"command":"node","args":[script.to_string_lossy(),log.to_string_lossy()],
        "blocked_tools":["blocked"]
    }}}))
    .unwrap();
    let loaded = host.apply_config_sync(config.clone());
    assert_eq!(loaded.tools.len(), 2, "{}", host.status_json());
    runner.attach_mcp_host(host.clone());
    let prefix = runner.mcp_model_tools_schema();
    assert_eq!(prefix, lazy::definitions());
    let list = runner
        .execute(CallId::new("list"), lazy::DISCOVER.into(), json!({"action":"list"}), CancellationToken::new())
        .await;
    assert!(!list.is_error, "{}", list.output);
    assert_eq!(
        serde_json::from_str::<Value>(&list.output).unwrap()["tools"],
        json!(["mcp__fixture__echo", "mcp__fixture__host_real_input"])
    );
    let describe = |name: &'static str| {
        runner.execute(
            CallId::new(format!("desc-{name}")),
            lazy::DISCOVER.into(),
            json!({"action":"describe","name":name}),
            CancellationToken::new(),
        )
    };
    let original = describe("mcp__fixture__echo").await;
    let schema = serde_json::from_str::<Value>(&original.output).unwrap();
    assert_eq!(
        &schema["definition"],
        loaded.tool_schema_values.iter().find(|s| s["name"] == "mcp__fixture__echo").unwrap()
    );
    let call =
        |id: &str, input: Value| runner.execute(CallId::new(id), lazy::CALL.into(), input, CancellationToken::new());
    let args = json!({"name":"mcp__fixture__echo","schema_id":schema["schema_id"],"arguments":{"text":"hello"}});
    assert!(!call("echo1", args.clone()).await.is_error);
    assert!(!call("echo2", args.clone()).await.is_error);
    assert_eq!(runner.mcp_model_tools_schema(), prefix);
    assert!(f
        .events(&sid, "tool.state")
        .iter()
        .any(|card| card["call_id"] == "echo2" && card["name"] == "mcp__fixture__echo"));
    assert!(f.events(&sid, "permission.requested").is_empty());
    let mut invalid = args.clone();
    invalid["arguments"] = json!({"text":17});
    assert!(call("invalid", invalid).await.is_error);
    assert!(describe("mcp__fixture__blocked").await.is_error);
    let mut reader = runner.clone();
    reader.readonly_tool_access = Some(true);
    assert!(reader.mcp_model_tools_schema().is_empty());
    assert!(reader.execute(CallId::new("reader"), lazy::CALL.into(), args, CancellationToken::new()).await.is_error);
    assert!(
        reader
            .execute(
                CallId::new("reader-list"),
                lazy::DISCOVER.into(),
                json!({"action":"list"}),
                CancellationToken::new()
            )
            .await
            .is_error
    );
    let input = describe("mcp__fixture__host_real_input").await;
    let schema = serde_json::from_str::<Value>(&input.output).unwrap();
    let waiting = tokio::spawn(call(
        "input",
        json!({"name":"mcp__fixture__host_real_input","schema_id":schema["schema_id"],"arguments":{"text":"not run"}}),
    ));
    let asked = questions(&f, &runner, 1).await;
    assert_eq!(asked[0]["action"], "mcp__fixture__host_real_input");
    answer(&f, &runner, &asked[0], PermissionDecisionKind::Reject);
    let result = waiting.await.unwrap();
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().lines().count(),
        2,
        "blocked / rejected calls must not reach fixture"
    );
    let mut eager = config;
    eager.eager_tool_definitions = true;
    host.apply_config_sync(eager);
    assert_eq!(runner.mcp_model_tools_schema(), runner.mcp_tools_schema());
    host.shutdown();
}
