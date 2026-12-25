//! `context(action: "new")` on the command line of AGY: its step ends, and the turn goes on in a new conversation.

use super::*;

/// Longer than the pause that ends a reply of the model.
const NEXT_REPLY: Duration = Duration::from_millis(700);

struct Session {
    f: Fixture,
    mock: Arc<AgyMock>,
    sid: String,
}

/// A process that says `text` in one request of `tokens`, and then waits for its tools until somebody ends it.
fn waits(conversation: &str, text: &str, tokens: u64) -> (Vec<String>, Duration) {
    let step = json!({"event":"step_update", "step_update":{
        "step_type":"agent_response", "state":"DONE", "step_index":0, "text_delta":text,
        "usage":{"input_tokens":tokens, "output_tokens":3, "cache_read_tokens":0, "thinking_tokens":1}
    }});
    (vec![agy_init_line(conversation), step.to_string()], Duration::from_secs(120))
}

fn answers(conversation: &str, text: &str) -> (Vec<String>, Duration) {
    (vec![agy_init_line(conversation), agy_result_line(conversation, text)], Duration::ZERO)
}

fn progress(next_step: &str) -> Value {
    json!({"task_id":"parser", "title":"Parser", "status":"in_progress", "text":"The lexer is done", "next_step":next_step})
}

impl Session {
    async fn new() -> Self {
        let f = Fixture::new();
        let mock = Arc::new(AgyMock::new());
        install_agy(&f.service.registry, mock.clone());
        let sid = create_agy_session(&f).await;
        Self { f, mock, sid }
    }

    async fn send(&self, id: &str, text: &str, processes: Vec<(Vec<String>, Duration)>) {
        for (lines, hold) in processes {
            self.mock.push(lines, hold);
        }
        let turn = json!({"session_id": self.sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
        self.f.service.turn_send(&self.f.admin, command(id, turn)).await.unwrap();
    }

    /// Waits until the model has sent `requests` requests since the session was created.
    async fn asked(&self, requests: usize) {
        self.f.until("a request of the model", || self.f.events(&self.sid, "context.usage").len() >= requests).await;
    }

    async fn call(&self, tool: &str, arguments: Value) -> Value {
        let env = self.mock.env.lock().unwrap().last().cloned().unwrap();
        call_tool(&env, tool, arguments).await
    }

    /// Ends the turn as the user does.
    async fn stop(&self) {
        let run = self.f.events(&self.sid, "run.started")[0]["run_id"].clone();
        let stop = json!({"session_id": self.sid, "run_id": run});
        self.f.service.turn_interrupt(&self.f.admin, command("stop", stop)).await.unwrap();
        self.f.runs_finish(&self.sid, 1).await;
    }

    async fn record(&self, next_step: &str) {
        let saved = self.call("ledger_append", progress(next_step)).await;
        assert_eq!(saved["ok"], true, "{saved}");
    }

    /// What the model said, message by message.
    fn said(&self) -> Vec<Value> {
        let messages = self.f.events(&self.sid, "message.finalized");
        messages.iter().filter(|m| m["role"] == "assistant").map(|m| m["text"].clone()).collect()
    }

    fn actions(&self) -> Value {
        let tools = self.f.service.registry.bridge_mcp().last_catalog(&self.sid);
        let context = tools.iter().find(|tool| tool["name"] == "context").unwrap();
        context["inputSchema"]["properties"]["action"]["enum"].clone()
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_window_in_a_turn_is_a_new_conversation_of_the_same_run() {
    let s = Session::new().await;
    s.send("go", "Fix the parser", vec![waits("first", "The lexer first.", 90), answers("second", "All fixed.")]).await;
    s.asked(1).await;
    let refused = s.call("context", json!({"action":"new"})).await;
    assert!(refused["ok"] == false && refused["output"].as_str().unwrap().contains("Ledger is stale"), "{refused}");
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (1, 0), "a refused request ends nothing");

    s.record("Fix the parser rules").await;
    let accepted = s.call("context", json!({"action":"new"})).await;
    assert_eq!(accepted["ok"], true, "{accepted}");
    s.f.runs_finish(&s.sid, 1).await;

    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (2, 1));
    assert!(!s.mock.last_argv().contains("--conversation"), "{}", s.mock.last_argv());
    let prompt = s.mock.stdin.lock().unwrap()[1].clone();
    for part in ["[Harness context handoff: continue the current task]", "Fix the parser rules", "The lexer is done"] {
        assert_eq!(prompt.matches(part).count(), 1, "{part} in {prompt}");
    }
    assert!(prompt.contains(r#""content":"Fix the parser\n"#), "the request of the user is there: {prompt}");
    assert!(!prompt.contains("interrupted"), "the model asked for it: {prompt}");
    assert_eq!(s.said(), ["The lexer first.", "All fixed."]);
    assert_eq!(s.f.events(&s.sid, "run.started").len(), 1);
    let finished = s.f.events(&s.sid, "run.finished");
    assert_eq!((finished.len(), &finished[0]["status"]), (1, &json!("succeeded")));
    assert_eq!(s.f.events(&s.sid, "context.api_window").len(), 1);
    // The step that was ended counts too.
    let used = "SELECT group_concat(input_uncached) FROM (SELECT input_uncached FROM usage ORDER BY request_key)";
    let used = || s.f.service.store.read_with(|c| Ok(c.query_row(used, [], |row| row.get::<_, String>(0))?)).unwrap();
    s.f.until("the usage of both steps", || used() == "90,11").await;
    let warnings = s.f.events(&s.sid, "provider.warning");
    assert!(!warnings.iter().any(|w| w["code"] == "BACKEND_CONTEXT_RESET"), "no history was lost: {warnings:?}");
    assert_eq!(load_backend_resume(&s.f.service.store, "agy", &s.sid).unwrap().as_deref(), Some("second"));

    s.send("next", "Thanks", vec![answers("second", "You are welcome.")]).await;
    s.f.runs_finish(&s.sid, 2).await;
    assert!(s.mock.last_argv().contains("--conversation second"), "{}", s.mock.last_argv());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_window_waits_for_the_other_calls_of_the_reply() {
    let s = Session::new().await;
    s.send("go", "Fix the parser", vec![waits("first", "Looking.", 90), answers("second", "Done.")]).await;
    s.asked(1).await;
    s.record("Fix the parser rules").await;
    let other = s.f.service.registry.bridge_mcp().tool_activity(&s.sid).start();
    let broken = json!({"task_id":"parser", "title":"Parser", "status":"nearly", "text":"x"});
    let (asked, ()) = tokio::join!(s.call("context", json!({"action":"new"})), async {
        tokio::time::sleep(NEXT_REPLY).await;
        assert_eq!(s.mock.killed_count(), 0, "another call of the reply still runs");
        assert_eq!(s.call("ledger_append", broken).await["ok"], false);
        drop(other);
    });
    assert!(asked["content"].to_string().contains("A ledger_append failed in this tool batch"), "{asked}");
    assert_eq!(s.mock.killed_count(), 0, "the model has to see the error first");

    // The next reply of the model.
    tokio::time::sleep(NEXT_REPLY).await;
    let asked = s.call("context", json!({"action":"new"})).await;
    assert_eq!(asked["ok"], true, "{asked}");
    s.f.runs_finish(&s.sid, 1).await;
    assert_eq!(s.said(), ["Looking.", "Done."]);
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (2, 1));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_requests_of_the_command_line_count_for_the_cooldown_of_a_switch() {
    let s = Session::new().await;
    let started = vec![waits("first", "One.", 90), waits("second", "Two.", 1000)];
    s.send("go", "Fix the parser", started).await;
    s.asked(1).await;
    s.record("Step two").await;
    s.call("context", json!({"action":"new"})).await;
    s.asked(2).await;
    s.record("Step three").await;
    let status: Value =
        serde_json::from_str(s.call("context", json!({"action":"status"})).await["output"].as_str().unwrap()).unwrap();
    assert_eq!((&status["requests_in_window"], &status["cooldown_remaining_requests"]), (&json!(1), &json!(29)));
    assert_eq!(status["cooldown_remaining_tokens"], status["cooldown_tokens"], "{status}");
    let refused = s.call("context", json!({"action":"new"})).await;
    assert!(refused["output"].as_str().unwrap().contains("Switch cooldown"), "{refused}");
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (2, 1));
    s.stop().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_who_stops_the_turn_gets_no_new_window() {
    let s = Session::new().await;
    s.send("go", "Fix the parser", vec![waits("first", "Looking.", 90), answers("second", "Done.")]).await;
    s.asked(1).await;
    s.record("Fix the parser rules").await;
    let other = s.f.service.registry.bridge_mcp().tool_activity(&s.sid).start();
    tokio::join!(s.call("context", json!({"action":"new"})), async {
        tokio::time::sleep(NEXT_REPLY).await;
        s.stop().await;
        drop(other);
    });
    assert_eq!(s.f.events(&s.sid, "run.finished")[0]["status"], "cancelled");
    assert_eq!((s.mock.call_count(), s.said()), (1, vec![json!("Looking.")]));
}

/// The tool keeps the list of tools it was started with in its cache, so a conversation that is under way keeps its bytes.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_that_an_older_version_opened_keeps_its_tools() {
    let s = Session::new().await;
    let key = format!("agy_tool_surface:{}", s.sid);
    let marker = |sql: &'static str| {
        let key = key.clone();
        s.f.service.store.write_with(move |tx, _| Ok(tx.execute(sql, [key])?)).unwrap()
    };
    s.send("one", "Hello", vec![answers("old", "Hi.")]).await;
    s.f.runs_finish(&s.sid, 1).await;
    assert_eq!(s.actions(), json!(["status", "new"]));
    let offered = s.f.service.registry.bridge_mcp().last_catalog(&s.sid);

    assert_eq!(marker("DELETE FROM meta WHERE key = ?1"), 1);
    s.send("two", "And now?", vec![answers("old", "Still here.")]).await;
    s.f.runs_finish(&s.sid, 2).await;
    assert!(s.mock.last_argv().contains("--conversation old"), "{}", s.mock.last_argv());
    assert_eq!(s.actions(), json!(["status"]));

    marker("INSERT INTO meta(key, value_json) VALUES (?1, '1')");
    s.send("three", "And now?", vec![answers("old", "Still here.")]).await;
    s.f.runs_finish(&s.sid, 3).await;
    let again = s.f.service.registry.bridge_mcp().last_catalog(&s.sid);
    assert_eq!(serde_json::to_vec(&again).unwrap(), serde_json::to_vec(&offered).unwrap());
}
