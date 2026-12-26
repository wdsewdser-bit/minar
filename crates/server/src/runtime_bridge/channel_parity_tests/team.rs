//! What the members of an Ultra team leave for a session.

use super::*;
use crate::runtime_bridge::test_support::{ask, has_read_all, seed_card};

/// A gateway of AGY that keeps the requests it gets and answers each with "ok".
async fn gateway(f: &Fixture) -> (Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = Arc::clone(&requests);
    let answers = axum::Router::new().fallback(move |body: axum::Json<Value>| {
        seen.lock().unwrap().push(body.0);
        let answer =
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]});
        async move { ([("content-type", "text/event-stream")], format!("data: {answer}\n\n")) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.service.registry.set_agy_gateway_url(format!("http://{}", listener.local_addr().unwrap()));
    (requests, tokio::spawn(async move { axum::serve(listener, answers).await.unwrap() }))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_behind_the_gateway_gets_the_news_of_its_team_once_and_remembers_them() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let (requests, server) = gateway(f).await;
    let sid = channels.open(AgyGateway, "team", true).await;
    seed_card(f, &sid);
    ask(f, &sid, "Which port does the service use?");
    for runs in [1, 2] {
        channels.turn(AgyGateway, &sid).await;
        f.runs_finish(&sid, runs).await;
    }
    let requests = requests.lock().unwrap();
    let news = requests.iter().map(|request| request.to_string().matches("Which port does the service use?").count());
    assert_eq!(news.collect::<Vec<_>>(), [1, 1]);
    let waiting = f.service.store.read_with(|db| harness_store::team::offer_window(db, &sid)).unwrap();
    assert!(waiting.is_none());
    server.abort();
    channels.gateway.abort();
}

/// Claude on its command line. The prompt says what the model does in its turn; it writes down what it got.
const MODEL: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const file = name => new URL(name, import.meta.url);
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
const session_id = 'native-' + process.pid;
let answers = 0;
// The client writes a row for every block of an answer, each with the usage so far.
const block = (id, content, output_tokens) => event('stream_message', { type: 'assistant', session_id,
  uuid: id + output_tokens, message: { id, content: [content], usage: { input_tokens: 90, output_tokens } } });
const row = (id, text, output_tokens) => block(id, { type: 'text', text }, output_tokens);
const say = text => row('answer-' + ++answers, text, 3);
const end = (result_text, is_error = false) => {
  event('stream_message', { type: 'result', session_id, is_error, result: result_text });
  event('turn_completed', { session_id, is_error, result_text });
  event('state_changed', { to: 'Idle' });
};
const written = async name => {
  while (!fs.existsSync(file(name))) await new Promise(done => setTimeout(done, 20));
};
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const { id, op, params = {} } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op === 'interrupt') return event('state_changed', { to: 'Idle' });
  if (op !== 'send_turn') return;
  const turn = JSON.stringify(params);
  fs.appendFileSync(file('turns.jsonl'), turn + '\n');
  const env = params.mcp_servers.harness.env;
  const headers = { 'content-type': 'application/json', 'x-harness-mcp-token': env.HARNESS_MCP_TOKEN,
    'x-harness-mcp-catalog': env.HARNESS_MCP_CATALOG };
  const call = async (tool, args) => {
    const body = JSON.stringify({ tool, arguments: args });
    return (await fetch(env.HARNESS_MCP_ENDPOINT, { method: 'POST', headers, body })).json();
  };
  const note = (name, value) => fs.writeFileSync(file(name), JSON.stringify(value));
  // Without a word: no answer stands between the messages that such a turn got and the next one.
  if (turn.match(/Stay\.|Finish\./g)?.pop() === 'Stay.') {
    block('call-' + ++answers, { type: 'tool_use', id: 'call-' + answers, name: 'mcp__harness__team', input: {} }, 3);
    await call('team', { action: 'read' });
    return fs.appendFileSync(file('stays'), '.');
  }
  say('Looking.');
  // A report names the task of the child that sent it: only the start of a prompt tells that the task is meant.
  if (turn.includes('Wait for a question.')) {
    await written('asked');
    note('told.json', await Promise.all([call('context', { action: 'status' }), call('context', { action: 'status' })]));
    await written('go-on');
    row('answer-1', 'Still looking.', 5);
    row('answer-1', 'Looking on.', 9);
    if (turn.includes('Then break off.')) return end('The terminal is gone', true);
    say('It has a question.');
  } else if (params.prompt.startsWith('Lead the check.')) {
    const team_card = { acceptance: { kind: 'judgment', criterion: 'It has read a.rs' } };
    note('sent.json', await call('subagent', { name: 'helper', kind: 'one_shot', context: 'fresh',
      model: 'claude/claude-opus-5-5', task: 'Check a.rs', team_card }));
  } else if (params.prompt.startsWith('Check a.rs')) {
    note('member.json', await call('team', { action: 'read' }));
  }
  end('Done.');
});
"#;

async fn send(f: &Fixture, sid: &str, text: &str) {
    let turn = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
    f.service.turn_send(&f.admin, command(&format!("{sid}-{text}"), turn)).await.unwrap();
}

/// How often each turn of the bridge got a text.
fn turns_with(dir: &Path, text: &str) -> Vec<usize> {
    let turns = std::fs::read_to_string(dir.join("turns.jsonl")).unwrap();
    turns.lines().map(|turn| turn.matches(text).count()).collect()
}

async fn note(f: &Fixture, dir: &Path, name: &str) -> Value {
    let read = || serde_json::from_slice(&std::fs::read(dir.join(name)).ok()?).ok();
    f.until(name, read).await
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_on_its_command_line_gets_questions_in_its_prompt_and_with_the_results_of_its_calls() {
    for (text, read) in [("Wait for a question.", true), ("Wait for a question. Then break off.", false)] {
        let channels = Channels::new().await;
        let f = &channels.f;
        let dir = f._dir.path().join(format!("read-{read}"));
        channels.use_script(ClaudeInteractive, &dir, MODEL);
        let sid = channels.open(ClaudeInteractive, &format!("asked-{read}"), true).await;
        seed_card(f, &sid);
        ask(f, &sid, "BEFORE THE TURN");
        send(f, &sid, text).await;
        f.until("the answer to the prompt", || has_read_all(f, &sid)).await;
        ask(f, &sid, "DURING THE TURN");
        std::fs::write(dir.join("asked"), "").unwrap();
        let told = note(f, &dir, "told.json").await;
        let times =
            told.as_array().unwrap().iter().map(|r| r["content"].to_string().matches("DURING THE TURN").count());
        assert_eq!(times.sum::<usize>(), 1, "{told}");
        assert!(!has_read_all(f, &sid), "the model has not answered since");
        std::fs::write(dir.join("go-on"), "").unwrap();
        f.runs_finish(&sid, 1).await;
        assert_eq!(has_read_all(f, &sid), read, "{text}");

        send(f, &sid, "Go on.").await;
        f.runs_finish(&sid, 2).await;
        assert_eq!(turns_with(&dir, "BEFORE THE TURN"), [1, 0], "{text}");
        assert_eq!(turns_with(&dir, "DURING THE TURN"), [0, usize::from(!read)], "{text}");
        assert!(has_read_all(f, &sid), "{text}");
        channels.gateway.abort();
    }
}

/// A main session gives a child a card. Its report starts the next turn of its owner.
async fn hand_out(f: &Fixture, sid: &str, mut card: Value) {
    card["context"] = json!("fresh");
    let sent = f.subagent(sid, card).await;
    assert!(!sent.is_error, "{}", sent.output);
    f.runs_finish(sid, 2).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_on_its_command_line_leads_a_team_and_holds_a_card() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let dir = f._dir.path().join("lead");
    channels.use_script(ClaudeInteractive, &dir, MODEL);
    f.service.registry.set_test_availability("claude", true);
    let sid = channels.open(ClaudeInteractive, "lead", true).await;
    send(f, &sid, "Hello.").await;
    f.runs_finish(&sid, 1).await;
    let lead = json!({"name": "lead", "kind": "lead", "model": "claude/claude-opus-5-5", "task": "Lead the check."});
    hand_out(f, &sid, lead).await;
    let (sent, member) = (note(f, &dir, "sent.json").await, note(f, &dir, "member.json").await);
    assert_eq!((&sent["ok"], &member["ok"]), (&json!(true), &json!(true)), "{sent} {member}");
    assert!(member["output"].as_str().unwrap().contains("helper"), "{member}");
    assert_eq!(turns_with(&dir, "[Team card]").iter().filter(|times| **times > 0).count(), 2);
    channels.gateway.abort();
}

/// Only one prompt has the news of the team. Every message that it held counts as read all the same.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_member_on_the_command_line_of_claude_comes_without_its_task() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let dir = f._dir.path().join("member");
    channels.use_script(ClaudeInteractive, &dir, MODEL);
    f.service.registry.set_test_availability("claude", true);
    let sid = channels.open(ClaudeInteractive, "member", true).await;
    send(f, &sid, "Hello.").await;
    f.runs_finish(&sid, 1).await;
    let task = json!({"name": "scan", "kind": "one_shot", "context": "fresh", "model": "claude/claude-opus-5-5",
        "task": "Check a.rs. Stay.", "team_card": {}});
    let sent = f.subagent(&sid, task).await;
    assert!(!sent.is_error, "{}", sent.output);
    let works = |turns: usize| {
        let stays = dir.join("stays");
        f.until("a turn that goes on", move || std::fs::read(&stays).is_ok_and(|stays| stays.len() == turns))
    };
    works(1).await;

    let member = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let (root, card) = (sid.clone(), member.clone());
    let store = &f.service.store;
    store.write_with(move |tx, _| harness_store::team::ask(tx, &root, &card, &card, "IS IT CLEAN")).unwrap();
    let tell = |text: &'static str| f.subagent(&sid, json!({"action": "send", "names": ["scan"], "task": text}));
    let told = tell("Look at b.rs too. Stay.").await;
    assert!(told.output.contains("delivered"), "{}", told.output);
    works(2).await;
    f.until("the end of the request that read the question", || has_read_all(f, &member)).await;
    let told = tell("And at c.rs. Finish.").await;
    assert!(told.output.contains("delivered"), "{}", told.output);
    f.runs_finish(&sid, 2).await;

    let parts = ["Check a.rs", "IS IT CLEAN", "Look at b.rs too", "And at c.rs"].map(|part| turns_with(&dir, part));
    let read = [1, 2, 3].map(|turn| [0, 1, 2, 3].map(|part| parts[part][turn] > 0));
    let expected = [[true, false, false, false], [false, true, true, false], [false, false, false, true]];
    assert_eq!(read, expected);
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_behind_the_gateway_holds_a_card() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let (requests, server) = gateway(f).await;
    f.service.registry.set_test_availability("agy", true);
    let sid = channels.open(AgyGateway, "cards", true).await;
    channels.turn(AgyGateway, &sid).await;
    f.runs_finish(&sid, 1).await;
    let criterion = json!({"acceptance": {"kind": "judgment", "criterion": "It has read a.rs"}});
    let task = json!({"name": "scan", "kind": "one_shot", "model": "agy/gemini-4-hydrogen-low", "task": "Check a.rs",
        "team_card": criterion});
    hand_out(f, &sid, task).await;
    let requests = requests.lock().unwrap();
    let member = requests.iter().find(|request| request.to_string().contains("[Team card]")).expect("the member");
    let tools = member["tools"][0]["functionDeclarations"].as_array().unwrap();
    let team = tools.iter().find(|tool| tool["name"] == "team").expect("a member has the tool");
    let actions = &team["parametersJsonSchema"]["properties"]["action"]["enum"];
    assert_eq!(actions, &json!(["read", "post_fact", "ask", "decide"]));
    server.abort();
    channels.gateway.abort();
}
