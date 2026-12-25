//! AGY as the main session, a lead and a member of an Ultra team.

use super::children::{push_endless_turn, Begins};
use super::windows::{answers, waits, Session};
use super::*;
use crate::bridge_mcp::team::TeamNews;
use crate::runtime_bridge::test_support::{ask, seed_card};
use harness_store::team;

const MODEL: &str = "agy/gemini-4-hydrogen-low";

/// One more request of the model that has ended with `text`. A process that [waits] has ended its request 0.
fn request(number: u64, text: &str) -> String {
    let step = json!({"event":"step_update", "step_update":{
        "step_type":"agent_response", "state":"DONE", "step_index":number, "text_delta":text,
        "usage":{"input_tokens":90, "output_tokens":3, "cache_read_tokens":0, "thinking_tokens":1}
    }});
    step.to_string()
}

/// Whether the model has read everything that its team wrote to it.
fn has_read_all(f: &Fixture, sid: &str) -> bool {
    f.service.store.read_with(|db| team::offer(db, sid)).unwrap().is_none()
}

fn times(text: &str, reply: &Value) -> usize {
    reply["content"].to_string().matches(text).count()
}

impl Session {
    async fn status(&self, process: usize) -> Value {
        self.call_from(process, "context", json!({"action":"status"})).await
    }

    fn prompt(&self, process: usize) -> String {
        self.mock.stdin.lock().unwrap()[process].clone()
    }

    /// The environment of the `process`th process, once it has started.
    async fn started(&self, process: usize) -> HashMap<String, String> {
        self.f.until("a process of AGY", || self.mock.env.lock().unwrap().get(process).cloned()).await
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_main_session_gets_questions_in_its_prompt_and_with_the_results_of_its_calls() {
    let s = Session::new().await;
    seed_card(&s.f, &s.sid);
    ask(&s.f, &s.sid, "BEFORE THE TURN");
    s.send("go", "Go on", vec![waits("first", "Looking.", 90)]).await;
    s.f.until("the end of the request that read the prompt", || has_read_all(&s.f, &s.sid)).await;
    assert_eq!(s.prompt(0).matches("BEFORE THE TURN").count(), 1, "{}", s.prompt(0));

    ask(&s.f, &s.sid, "DURING THE TURN");
    let (one, two) = tokio::join!(s.status(0), s.status(0));
    assert_eq!(times("DURING THE TURN", &one) + times("DURING THE TURN", &two), 1, "{one} {two}");
    assert!(!has_read_all(&s.f, &s.sid), "no request with the result has ended yet");
    s.mock.says(0, request(1, "It has a question. "));
    s.mock.says(0, request(2, "Answering. "));
    s.f.until("the end of the request that read the result", || has_read_all(&s.f, &s.sid)).await;
    s.mock.ends_with(0, agy_result_line("first", "Done."));
    s.f.runs_finish(&s.sid, 1).await;

    s.send("next", "Go on", vec![answers("first", "Done.")]).await;
    s.f.runs_finish(&s.sid, 2).await;
    assert!(!s.prompt(1).contains("THE TURN"), "{}", s.prompt(1));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_that_a_stopped_turn_did_not_read_comes_again() {
    let s = Session::new().await;
    seed_card(&s.f, &s.sid);
    s.send("go", "Go on", vec![waits("first", "Looking.", 90)]).await;
    s.asked(1).await;
    ask(&s.f, &s.sid, "DURING THE TURN");
    let told = s.status(0).await;
    assert_eq!(times("DURING THE TURN", &told), 1, "{told}");
    s.stop().await;
    assert!(!has_read_all(&s.f, &s.sid));

    s.send("next", "Go on", vec![answers("first", "Answered.")]).await;
    s.f.runs_finish(&s.sid, 2).await;
    assert_eq!(s.prompt(1).matches("DURING THE TURN").count(), 1, "{}", s.prompt(1));
    assert!(has_read_all(&s.f, &s.sid));
}

/// The program can report the end of a request after the calls of that request have their results.
#[harness_fixture_test::test]
async fn the_news_of_a_result_count_as_read_at_the_end_of_the_second_request_after_it() {
    let f = Fixture::new();
    let sid = f.create();
    seed_card(&f, &sid);
    ask(&f, &sid, "IN THE PROMPT");
    let in_prompt = f.service.store.read_with(|db| team::offer_window(db, &sid)).unwrap().unwrap().through;
    let news = TeamNews::new(f.service.store.clone(), sid.clone(), Some(in_prompt));
    assert_eq!(news.next(), None, "the prompt has it");
    news.request_ended(false).await;
    assert!(has_read_all(&f, &sid));

    ask(&f, &sid, "WITH A RESULT");
    assert!(news.next().unwrap().contains("WITH A RESULT"));
    assert_eq!(news.next(), None, "another call has it");
    news.request_ended(false).await;
    assert!(!has_read_all(&f, &sid), "this can be the request that made the call");
    news.request_ended(false).await;
    assert!(has_read_all(&f, &sid));

    ask(&f, &sid, "WITH THE LAST RESULT");
    assert!(news.next().unwrap().contains("WITH THE LAST RESULT"));
    news.request_ended(true).await;
    assert!(has_read_all(&f, &sid), "after the answer of the model nothing is left to read");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_on_agy_backs_its_card_with_what_it_read_and_its_owner_accepts_it() {
    let s = Session::new().await;
    seed_card(&s.f, &s.sid);
    s.f.service.registry.set_test_availability("agy", true);
    let workspace = s.f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(workspace.join("a.rs"), "fn a() {}").unwrap();
    s.send("go", "Go on", vec![waits("main", "Looking.", 90), waits("scan", "Reading.", 90)]).await;
    s.asked(1).await;
    let tools = listed_tools(&s.started(0).await).await;
    let dispatch = tools.iter().find(|tool| tool["name"] == "subagent").expect("the main session dispatches");
    let card = dispatch["inputSchema"]["properties"]["team_card"]["description"].as_str().unwrap();
    assert!(card.contains("child on the Claude SDK, AGY or a native API"), "{card}");

    let card = json!({"acceptance":{"kind":"judgment", "criterion":"It has read a.rs"}});
    let task = json!({"name":"scan", "kind":"one_shot", "context":"fresh", "model":MODEL, "task":"Check a.rs",
        "team_card":card});
    let sent = s.call_from(0, "subagent", task).await;
    assert_eq!(sent["ok"], true, "{sent}");

    let member = s.started(1).await;
    assert!(s.prompt(1).contains("Check a.rs") && s.prompt(1).contains("[Team card]"), "{}", s.prompt(1));
    let tools = listed_tools(&member).await;
    let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name);
    let actions = &tool("team").expect("a member has the tool")["inputSchema"]["properties"]["action"]["enum"];
    assert_eq!(actions, &json!(["read", "post_fact", "ask", "decide"]));
    assert!(tool("subagent").is_none(), "a member dispatches nobody");
    let read = call_tool(&member, "read", json!({"path":"a.rs"})).await["content"].to_string();
    let evidence = read.split("Evidence handle: ").nth(1).unwrap_or_else(|| panic!("{read}"));
    let evidence = evidence.split(['"', '\\']).next().unwrap();
    let fact = json!({"action":"post_fact", "text":"a.rs IS CLEAN", "evidence":evidence});
    let posted = call_tool(&member, "team", fact).await;
    assert_eq!(posted["ok"], true, "{posted}");
    let board = s.call_from(0, "team", json!({"action":"read"})).await["content"].to_string();
    assert!(board.contains("a.rs IS CLEAN") && board.contains(evidence), "{board}");

    // Its report starts the next turn of the owner.
    s.mock.ends_with(0, agy_result_line("main", "Waiting."));
    s.f.runs_finish(&s.sid, 1).await;
    let (lines, hold) = waits("main", "Accepting.", 90);
    s.mock.push(lines, hold);
    s.mock.says(1, request(1, "Nothing is wrong."));
    s.mock.ends_with(1, agy_result_line("scan", ""));
    s.started(2).await;
    assert!(s.prompt(2).contains("Nothing is wrong."), "{}", s.prompt(2));
    let accepted = s.call_from(2, "team", json!({"action":"accept", "card":"scan", "evidence":evidence})).await;
    assert_eq!(accepted["ok"], true, "{accepted}");
    let state = "SELECT card_state FROM team_cards WHERE label='scan'";
    let state = s.f.service.store.read_with(|c| Ok(c.query_row(state, [], |row| row.get::<_, String>(0))?));
    assert_eq!(state.unwrap(), "accepted");
}

/// Only one prompt has the news of the team. Every message that it held counts as read all the same.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_member_that_got_news_comes_without_its_task() {
    let s = Session::new().await;
    seed_card(&s.f, &s.sid);
    s.f.service.registry.set_test_availability("agy", true);
    s.send("go", "Go on", vec![waits("main", "Looking.", 90)]).await;
    s.asked(1).await;
    push_endless_turn(&s.mock, Begins::WithACall);
    push_endless_turn(&s.mock, Begins::WithACall);
    let (lines, hold) = answers("noticed", "wrapped up");
    s.mock.push(lines, hold);
    let card = json!({"acceptance":{"kind":"judgment", "criterion":"It has read a.rs"}});
    let task = json!({"name":"scan", "kind":"one_shot", "context":"fresh", "model":MODEL, "task":"Check a.rs",
        "team_card":card});
    let sent = s.call_from(0, "subagent", task).await;
    assert_eq!(sent["ok"], true, "{sent}");
    s.started(1).await;

    let member = s.f.events(&s.sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let question = json!({"action":"ask", "card":"scan", "owner":"scan", "text":"IS IT CLEAN"});
    let asked = s.call_from(0, "team", question).await;
    assert_eq!(asked["ok"], true, "{asked}");
    for (process, message) in [(2, "Look at b.rs too"), (3, "And at c.rs")] {
        let sent = json!({"action":"send", "names":["scan"], "task":message});
        let sent = s.call_from(0, "subagent", sent).await;
        assert!(sent["content"].to_string().contains("delivered"), "{sent}");
        s.started(process).await;
        s.f.until("the end of the request that read the question", || has_read_all(&s.f, &member)).await;
    }
    let parts = ["Check a.rs", "IS IT CLEAN", "Look at b.rs too", "And at c.rs"];
    let read = [1, 2, 3].map(|process| parts.map(|part| s.prompt(process).contains(part)));
    let expected = [[true, false, false, false], [false, true, true, false], [false, false, false, true]];
    assert_eq!(read, expected, "{:#?}", s.mock.stdin.lock().unwrap());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_on_agy_gives_its_resident_one_task_after_the_other() {
    let s = Session::new().await;
    seed_card(&s.f, &s.sid);
    s.f.service.registry.set_test_availability("agy", true);
    let started = vec![waits("main", "Looking.", 90), waits("lead", "Leading.", 90), waits("helper", "Reading.", 90)];
    s.send("go", "Go on", started).await;
    s.asked(1).await;
    let lead = json!({"name":"lead", "kind":"lead", "context":"fresh", "model":MODEL, "task":"Check the parser"});
    let sent = s.call_from(0, "subagent", lead).await;
    assert_eq!(sent["ok"], true, "{sent}");

    let tools = listed_tools(&s.started(1).await).await;
    let dispatch = tools.iter().find(|tool| tool["name"] == "subagent").expect("a lead dispatches");
    assert_eq!(dispatch["inputSchema"]["properties"]["kind"]["enum"], json!(["one_shot", "resident"]));
    let helper = json!({"name":"helper", "kind":"resident", "context":"fresh", "model":MODEL, "task":"Read the lexer"});
    let sent = s.call_from(1, "subagent", helper).await;
    assert_eq!(sent["ok"], true, "{sent}");
    let tools = listed_tools(&s.started(2).await).await;
    assert!(!tools.iter().any(|tool| tool["name"] == "subagent"), "a resident dispatches nobody");

    // The lead waits without a process until its member has reported.
    s.mock.ends_with(1, agy_result_line("lead", "I wait for the helper."));
    for (lines, hold) in [waits("lead", "It has reported.", 90), waits("helper", "Reading on.", 90)] {
        s.mock.push(lines, hold);
    }
    s.mock.says(2, request(1, "THE LEXER IS CLEAN"));
    s.mock.ends_with(2, agy_result_line("helper", ""));
    s.started(3).await;
    assert!(s.mock.last_argv().contains("--conversation lead"), "{}", s.mock.last_argv());
    assert!(s.prompt(3).contains("THE LEXER IS CLEAN"), "{}", s.prompt(3));
    let sent = s.call_from(3, "subagent", json!({"resume":"helper", "task":"Now read the grammar"})).await;
    assert_eq!(sent["ok"], true, "{sent}");
    s.started(4).await;
    assert!(s.mock.last_argv().contains("--conversation helper"), "{}", s.mock.last_argv());
    assert!(s.prompt(4).contains("Now read the grammar"), "{}", s.prompt(4));
}
