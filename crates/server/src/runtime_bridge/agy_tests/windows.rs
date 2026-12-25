//! `context(action: "new")` on the command line of AGY: its step ends, and the turn goes on in a new conversation.

use super::*;

/// Longer than the pause that ends a reply of the model.
pub(super) const NEXT_REPLY: Duration = Duration::from_millis(700);

/// A session whose model is on the command line.
pub(super) struct Session {
    pub(super) f: Fixture,
    pub(super) mock: Arc<AgyMock>,
    pub(super) sid: String,
}

/// A process that says `text` in one request of `tokens`, and then waits for its tools until somebody ends it.
pub(super) fn waits(conversation: &str, text: &str, tokens: u64) -> (Vec<String>, Duration) {
    let step = json!({"event":"step_update", "step_update":{
        "step_type":"agent_response", "state":"DONE", "step_index":0, "text_delta":text,
        "usage":{"input_tokens":tokens, "output_tokens":3, "cache_read_tokens":0, "thinking_tokens":1}
    }});
    (vec![agy_init_line(conversation), step.to_string()], Duration::from_secs(120))
}

pub(super) fn answers(conversation: &str, text: &str) -> (Vec<String>, Duration) {
    (vec![agy_init_line(conversation), agy_result_line(conversation, text)], Duration::ZERO)
}

/// A process that says `text`, and whose request is then refused.
fn is_refused(conversation: &str, text: &str) -> (Vec<String>, Duration) {
    let (mut lines, _) = waits(conversation, text, 90);
    let result = json!({"conversation_id":conversation, "status":"ERROR", "error":"safeguards flagged this message"});
    lines.push(json!({"event":"result", "result":result}).to_string());
    (lines, Duration::ZERO)
}

fn progress(next_step: &str) -> Value {
    json!({"task_id":"parser", "title":"Parser", "status":"in_progress", "text":"The lexer is done", "next_step":next_step})
}

impl Session {
    pub(super) async fn new() -> Self {
        let f = Fixture::new();
        let mock = Arc::new(AgyMock::new());
        install_agy(&f.service.registry, mock.clone());
        let sid = create_agy_session(&f).await;
        Self { f, mock, sid }
    }

    pub(super) async fn send(&self, id: &str, text: &str, processes: Vec<(Vec<String>, Duration)>) {
        for (lines, hold) in processes {
            self.mock.push(lines, hold);
        }
        let turn = json!({"session_id": self.sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
        self.f.service.turn_send(&self.f.admin, command(id, turn)).await.unwrap();
    }

    /// Waits until the model has sent `requests` requests since the session was created.
    pub(super) async fn asked(&self, requests: usize) {
        self.f.until("a request of the model", || self.f.events(&self.sid, "context.usage").len() >= requests).await;
    }

    pub(super) async fn call(&self, tool: &str, arguments: Value) -> Value {
        let last = self.mock.call_count() - 1;
        self.call_from(last, tool, arguments).await
    }

    /// Calls a tool as the `process`th process does.
    pub(super) async fn call_from(&self, process: usize, tool: &str, arguments: Value) -> Value {
        let env = self.mock.env.lock().unwrap()[process].clone();
        call_tool(&env, tool, arguments).await
    }

    /// Ends the turn as the user does.
    pub(super) async fn stop(&self) {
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
    pub(super) fn said(&self) -> Vec<Value> {
        let messages = self.f.events(&self.sid, "message.finalized");
        messages.iter().filter(|m| m["role"] == "assistant").map(|m| m["text"].clone()).collect()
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_request_goes_on_in_a_new_conversation() {
    let s = Session::new().await;
    s.send("go", "Fix the parser", vec![is_refused("first", "Looking."), answers("second", "Done.")]).await;
    s.f.runs_finish(&s.sid, 1).await;
    assert_eq!(s.f.events(&s.sid, "run.finished")[0]["status"], "succeeded");
    assert_eq!(s.mock.call_count(), 2);
    assert!(!s.mock.last_argv().contains("--conversation"), "{}", s.mock.last_argv());
    let prompt = s.mock.stdin.lock().unwrap()[1].clone();
    assert!(prompt.contains("Fix the parser") && !prompt.contains("Looking."), "{prompt}");
    assert_eq!(s.said(), ["Done."]);
    let warnings = s.f.events(&s.sid, "provider.warning");
    assert_eq!(warnings.iter().filter(|w| w["code"] == "SAFETY_BLOCK_RETRY").count(), 1, "{warnings:?}");
}

/// The session keeps a turn in its window. The model is told so, and hears at the percentages of the user how full the
/// window is. Only a refused request still gets a new one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_stays_in_its_window_where_the_session_says_so() {
    let s = Session::new().await;
    let patch =
        json!({"enable_claude_in_turn_handoff":false, "handoff_soft_remind_percent":60, "handoff_force_percent":80});
    let switches = json!({"scope":"session", "id":s.sid, "patch":patch});
    s.f.service.features_set(&s.f.admin, command("switches", switches)).await.unwrap();
    let limit = s.f.service.registry.resolve_context_window("agy", "gemini-4-hydrogen").tokens;
    s.send("go", "Fix the parser", vec![waits("first", "Looking.", limit * 85 / 100)]).await;
    s.asked(1).await;
    s.record("Fix the parser rules").await;
    let status = s.call("context", json!({"action":"status"})).await;
    let status: Value = serde_json::from_str(status["output"].as_str().unwrap()).unwrap();
    assert_eq!((&status["automatic"], &status["level"]), (&json!(true), &json!(3)), "{status}");
    let refused = s.call("context", json!({"action":"new"})).await;
    assert!(refused["output"].as_str().unwrap().contains("Window switches are automatic"), "{refused}");
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (1, 0));
    s.stop().await;

    s.send("again", "Fix the lexer", vec![is_refused("second", "Reading."), answers("third", "Done.")]).await;
    s.f.runs_finish(&s.sid, 2).await;
    assert_eq!(s.f.events(&s.sid, "run.finished")[1]["status"], "succeeded");
    assert_eq!(s.mock.call_count(), 3);
    assert!(s.mock.stdin.lock().unwrap()[2].contains("Fix the lexer"));
}
