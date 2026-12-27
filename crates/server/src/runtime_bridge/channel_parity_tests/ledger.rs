//! A model that cannot open a new window inside a turn keeps a ledger as well, and the next window begins with it.

use super::*;

/// A Claude bridge. The model writes to the ledger unless it knows the entry already, and asks for a new window. It can
/// also do so in a program. Its answer says what it got.
const MODEL: &str = r#"
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const { id, op, params = {} } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op !== 'send_turn') return;
  const env = params.mcp_servers.harness.env;
  const headers = { 'content-type': 'application/json', 'x-harness-mcp-token': env.HARNESS_MCP_TOKEN,
    'x-harness-mcp-catalog': env.HARNESS_MCP_CATALOG };
  const call = async (tool, args) => {
    const body = JSON.stringify({ tool, arguments: args });
    const reply = await fetch(env.HARNESS_MCP_ENDPOINT, { method: 'POST', headers, body });
    const { is_error, output } = await reply.json();
    return { is_error, output };
  };
  const got = { handoff: params.context_handoff ?? null, knows: JSON.stringify(params).includes('Measure the other half.') };
  if (JSON.stringify(params).includes('Use a program.')) {
    const code = `const task = { task_id: 'measure', title: 'Measure it', status: 'in_progress' };
      await h.ledger_append({ ...task, text: 'One half is done.', next_step: 'Measure the other half.' });
      const { entries } = await h.ledger_read({});
      return [entries[0].next_step, await h.history({ action: 'search', query: 'Use a' })];`;
    got.program = await call('run_code', { code });
  } else if (!got.knows) {
    got.append = await call('ledger_append', { task_id: 'measure', title: 'Measure it', status: 'in_progress',
      text: 'One half is done.', next_step: 'Measure the other half.', work_style: 'The first run is slow.' });
    got.read = await call('ledger_read', {});
    got.status = await call('context', { action: 'status' });
    got.new = await call('context', { action: 'new' });
  }
  const text = JSON.stringify(got), session_id = 'native-' + process.pid;
  const message = { type: 'assistant', session_id, uuid: 'answer', message: { content: [{ type: 'text', text }] } };
  emit({ type: 'event', event: 'stream_message', data: message });
  emit({ type: 'event', event: 'stream_message', data: { type: 'result', session_id, is_error: false, result: text } });
  emit({ type: 'event', event: 'turn_completed', data: { session_id, is_error: false } });
  emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
});
"#;

async fn ask(f: &Fixture, sid: &str, turn: usize, text: &str) -> Value {
    let input = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
    f.service.turn_send(&f.admin, command(&format!("{sid}-{turn}"), input)).await.unwrap();
    f.runs_finish(sid, turn).await;
    let answer = f.finalized(sid).await;
    serde_json::from_str(answer["text"].as_str().unwrap()).unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_keeps_a_ledger_where_the_window_changes_only_between_two_turns() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in [ClaudeInteractive, ClaudeSdk] {
        let bridge = channels.use_script(channel, f._dir.path(), MODEL);
        let sid = channels.open_with(channel, "ledger", false).await;
        // The summary for the next window has no place for numbered notes: what this model has learned stays in the entry.
        let numbered = json!({"scope": "session", "id": sid, "patch": {"numbered_experience": true}});
        f.service.features_set(&f.admin, command(&format!("{sid}-numbered"), numbered)).await.unwrap();

        let got = ask(f, &sid, 1, "Go on.").await;
        assert_eq!((&got["handoff"], &got["knows"]), (&Value::Null, &json!(false)), "{channel:?}");
        for (call, refused) in [("append", false), ("read", false), ("status", false), ("new", true)] {
            assert_eq!(got[call]["is_error"], refused, "{channel:?} {call}: {got}");
        }
        let entries: Value = serde_json::from_str(got["read"]["output"].as_str().unwrap()).unwrap();
        let entry = &entries["entries"][0];
        let kept = (&entry["next_step"], &entry["work_style"]);
        assert_eq!(kept, (&json!("Measure the other half."), &json!("The first run is slow.")), "{channel:?}: {got}");

        // A client that waits for another turn hears that none comes. This is the last event.
        let skipped = || !f.events(&sid, "context.bridge_auto_handoff_skipped").is_empty();
        f.until("the news that the turn does not go on", skipped).await;
        let window = json!({"session_id": sid, "expected_seq": f.seq(&sid), "mode": "skeletal_handoff"});
        let window = command(&format!("{sid}-window"), window);
        f.service.session_context_mutate(&f.admin, "session.compact", window).await.unwrap();
        assert_eq!(ask(f, &sid, 2, "Go on.").await["knows"], true, "{channel:?}");
        bridge.shutdown(Duration::from_secs(2)).await;
    }
    channels.gateway.abort();
}

/// The description of run_code says so on every channel.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_of_claude_uses_the_ledger_and_the_history() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for (channel, in_turn) in
        [(ClaudeSdk, true), (ClaudeSdk, false), (ClaudeInteractive, true), (ClaudeInteractive, false)]
    {
        let bridge = channels.use_script(channel, f._dir.path(), MODEL);
        let sid = channels.open_with(channel, &format!("program-{in_turn}"), in_turn).await;
        let got = ask(f, &sid, 1, "Use a program.").await;
        let output = got["program"]["output"].as_str().unwrap();
        for part in ["Measure the other half.", "Use a program."] {
            assert!(output.contains(part), "{channel:?}, in a turn: {in_turn}: no {part} in {got}");
        }
        bridge.shutdown(Duration::from_secs(2)).await;
    }
    channels.gateway.abort();
}
