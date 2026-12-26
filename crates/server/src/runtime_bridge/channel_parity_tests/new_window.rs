//! Claude on its command line opens a new window inside a turn: the step of the client ends, and the turn goes on in a new
//! conversation.

use super::*;

/// A Claude bridge. In its first step the model asks for a new window or for a deployment, or its request is refused. It
/// writes down what it got.
pub(super) const MODEL: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
const idle = () => event('state_changed', { to: 'Idle' });
const session_id = 'native-' + process.pid;
const reply = (id, content) => event('stream_message', { type: 'assistant', session_id, uuid: id,
  message: { id, content: [content], usage: { input_tokens: 90, output_tokens: 3 } } });
const say = text => reply('answer', { type: 'text', text });
const end = (result_text, is_error) => {
  event('stream_message', { type: 'result', session_id, is_error, result: result_text });
  event('turn_completed', { session_id, is_error, result_text });
  idle();
};
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const { id, op, params = {} } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op === 'interrupt') return idle();
  if (op !== 'send_turn') return;
  const turn = JSON.stringify(params);
  fs.appendFileSync(new URL('turns.jsonl', import.meta.url), turn + '\n');
  const goes_on = ['Harness context handoff', 'you are now in a new window', 'the rollover budget is used up', 'THE VERDICT'];
  if (goes_on.some(part => turn.includes(part))) {
    say('Done.');
    return end('Done.', false);
  }
  if (turn.includes('Say nothing.')) reply('call', { type: 'tool_use', id: 'call', name: 'mcp__harness__context', input: {} });
  else say('Looking.');
  if (turn.includes('Refuse this.')) return end('safeguards flagged this message', true);
  const env = params.mcp_servers.harness.env;
  const headers = { 'content-type': 'application/json', 'x-harness-mcp-token': env.HARNESS_MCP_TOKEN,
    'x-harness-mcp-catalog': env.HARNESS_MCP_CATALOG };
  const call = async (tool, args) => {
    const body = JSON.stringify({ tool, arguments: args });
    return (await fetch(env.HARNESS_MCP_ENDPOINT, { method: 'POST', headers, body })).json();
  };
  const note = (name, value) => fs.writeFileSync(new URL(name, import.meta.url), JSON.stringify(value));
  if (turn.includes('Deploy it.')) return note('queued.json', { answer: await call('deploy_hot', { release_dir: process.cwd() }), session_id });
  // The calls do not come in the stream of the messages. One that is faster than the size of the answer finds an empty
  // context.
  while (!/"input_tokens": [1-9]/.test((await call('context', { action: 'status' })).output));
  const early = await call('context', { action: 'new' });
  await call('ledger_append', { task_id: 'measure', title: 'Measure it', status: 'in_progress',
    text: 'One half is done.', next_step: 'Measure the other half.' });
  const status = await call('context', { action: 'status' });
  note('got.json', { early, status });
  await call('context', { action: 'new' });
});
"#;

/// Runs one turn that needs two windows. Returns the session, and what the bridge got for each window.
async fn in_two_windows(channels: &Channels, channel: Channel, in_turn: bool, text: &str) -> (String, Vec<String>) {
    let f = &channels.f;
    let dir = f._dir.path().join(format!("{channel:?}-{in_turn}"));
    let bridge = channels.use_script(channel, &dir, MODEL);
    let sid = channels.open_with(channel, &format!("window-{in_turn}"), in_turn).await;
    let turn = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
    f.service.turn_send(&f.admin, command(&format!("{sid}-turn"), turn)).await.unwrap();
    f.runs_finish(&sid, 1).await;
    bridge.shutdown(Duration::from_secs(2)).await;
    assert_eq!(f.events(&sid, "run.started").len(), 1, "{channel:?}");
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded", "{channel:?}");
    let turns = std::fs::read_to_string(dir.join("turns.jsonl")).unwrap();
    (sid, turns.lines().map(str::to_owned).collect())
}

/// What the model said, message by message.
pub(super) fn said(f: &Fixture, sid: &str) -> Vec<Value> {
    let messages = f.events(sid, "message.finalized");
    messages.iter().filter(|m| m["role"] == "assistant").map(|m| m["text"].clone()).collect()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_on_its_command_line_opens_a_new_window_inside_its_turn() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let (sid, turns) = in_two_windows(&channels, ClaudeInteractive, true, "Measure it.").await;
    let got = std::fs::read(f._dir.path().join("ClaudeInteractive-true").join("got.json")).unwrap();
    let got: Value = serde_json::from_slice(&got).unwrap();
    assert!(got["early"]["output"].as_str().unwrap().contains("Ledger is stale"), "{got}");
    let status: Value = serde_json::from_str(got["status"]["output"].as_str().unwrap()).unwrap();
    assert_eq!((&status["input_tokens"], &status["requests_in_window"]), (&json!(90), &json!(1)), "{status}");

    assert_eq!(turns.len(), 2);
    for part in ["[Harness context handoff: continue the current task]", "Measure the other half.", "Measure it."] {
        assert!(turns[1].contains(part), "{part} in {}", turns[1]);
    }
    assert_eq!(said(f, &sid), ["Looking.", "Done."]);
    assert_eq!(f.events(&sid, "context.api_window").len(), 1);
    channels.gateway.abort();
}

/// The conversation goes on when a child has no window left, and it knows the task: only the reason is new.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_of_claude_on_its_command_line_hears_only_that_its_windows_are_used_up() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let dir = f._dir.path().join("child");
    let bridge = channels.use_script(ClaudeInteractive, &dir, MODEL);
    let sid = channels.open_with(ClaudeInteractive, "parent", true).await;
    let task = json!({"name":"scan", "model":"claude/claude-opus-5-5", "context":"fresh", "max_rollovers":0,
        "background":false, "task":"Say nothing. Measure it."});
    let result = f.subagent(&sid, task).await;
    assert!(!result.is_error && result.output.contains("Done."), "{}", result.output);
    bridge.shutdown(Duration::from_secs(2)).await;

    let turns = std::fs::read_to_string(dir.join("turns.jsonl")).unwrap();
    let [first, second] = turns.lines().collect::<Vec<_>>()[..] else { panic!("two turns, not {turns}") };
    assert!(first.contains("Measure it."), "{first}");
    assert!(second.contains("the rollover budget is used up"), "{second}");
    assert!(!second.contains("Measure it."), "{second}");
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_request_of_claude_goes_on_in_a_new_conversation() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for (channel, in_turn) in [(ClaudeInteractive, true), (ClaudeInteractive, false), (ClaudeSdk, false)] {
        let (sid, turns) = in_two_windows(&channels, channel, in_turn, "Refuse this.").await;
        let case = format!("{channel:?}, in a turn: {in_turn}");
        assert_eq!(turns.len(), 2, "{case}");
        assert!(turns[1].contains("Refuse this."), "{case}: {}", turns[1]);
        assert!(!turns[1].contains("Looking."), "{case}: {}", turns[1]);
        assert_eq!(said(f, &sid), ["Done."], "{case}");
        let warnings = f.events(&sid, "provider.warning");
        assert_eq!(warnings.iter().filter(|w| w["code"] == "SAFETY_BLOCK_RETRY").count(), 1, "{case}: {warnings:?}");
    }
    channels.gateway.abort();
}
