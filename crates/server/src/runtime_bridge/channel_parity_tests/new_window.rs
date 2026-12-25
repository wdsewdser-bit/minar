//! Claude on its command line opens a new window inside a turn: the step of the client ends, and the turn goes on in a new
//! conversation.

use super::*;

/// A Claude bridge. In its first window the model asks for a new one, or its request is refused. It writes down what it got.
const MODEL: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
const idle = () => event('state_changed', { to: 'Idle' });
const session_id = 'native-' + process.pid;
const say = text => event('stream_message', { type: 'assistant', session_id, uuid: 'answer',
  message: { id: 'answer', content: [{ type: 'text', text }], usage: { input_tokens: 90, output_tokens: 3 } } });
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
  if (turn.includes('Harness context handoff') || turn.includes('you are now in a new window')) {
    say('Done.');
    return end('Done.', false);
  }
  say('Looking.');
  if (turn.includes('Refuse this.')) return end('safeguards flagged this message', true);
  const env = params.mcp_servers.harness.env;
  const headers = { 'content-type': 'application/json', 'x-harness-mcp-token': env.HARNESS_MCP_TOKEN,
    'x-harness-mcp-catalog': env.HARNESS_MCP_CATALOG };
  const call = async (tool, args) => {
    const body = JSON.stringify({ tool, arguments: args });
    return (await fetch(env.HARNESS_MCP_ENDPOINT, { method: 'POST', headers, body })).json();
  };
  const early = await call('context', { action: 'new' });
  await call('ledger_append', { task_id: 'measure', title: 'Measure it', status: 'in_progress',
    text: 'One half is done.', next_step: 'Measure the other half.' });
  const status = await call('context', { action: 'status' });
  fs.writeFileSync(new URL('got.json', import.meta.url), JSON.stringify({ early, status }));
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
fn said(f: &Fixture, sid: &str) -> Vec<Value> {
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
