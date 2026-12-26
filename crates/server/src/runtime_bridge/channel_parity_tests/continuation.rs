//! A turn that ends with a high context and asks for it goes on in a new window by itself, on every channel.

use super::agy_tests::call_tool;
use super::*;
use crate::bridge_mcp::window::AUTO_WAKE_PROMPT;
use harness_types::TokenUsage;

/// What the model says before it writes to the ledger. A new window knows it only from the summary.
const OLD: &str = "The first half took an hour.";
const IN_THE_SUMMARY: &str = "ASSISTANT] The first half took an hour.";
/// How the message begins that has the ledger in it.
const HANDOFF: &str = "[Harness context handoff: continue the current task]";
const NEXT: &str = "Measure the other half.";
const HALF: &str = "One half is measured.";
const ALL: &str = "Both halves are measured.";

/// A Claude bridge. The model writes to the ledger unless it knows the entry already.
const MODEL: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
const session_id = 'native-' + process.pid;
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const { id, op, params = {} } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op !== 'send_turn') return;
  const turn = JSON.stringify(params);
  fs.appendFileSync(new URL('turns.jsonl', import.meta.url), turn + '\n');
  const knows = turn.includes('Measure the other half.');
  const say = (text, input_tokens) => event('stream_message', { type: 'assistant', session_id, uuid: text,
    message: { id: text, content: [{ type: 'text', text }], usage: { input_tokens, output_tokens: 3 } } });
  if (!knows) {
    say('The first half took an hour.', SIZE_1);
    const env = params.mcp_servers.harness.env;
    const headers = { 'content-type': 'application/json', 'x-harness-mcp-token': env.HARNESS_MCP_TOKEN,
      'x-harness-mcp-catalog': env.HARNESS_MCP_CATALOG };
    const call = async (tool, args) => {
      const body = JSON.stringify({ tool, arguments: args });
      return (await fetch(env.HARNESS_MCP_ENDPOINT, { method: 'POST', headers, body })).json();
    };
    // The calls do not come in the stream of the messages. One that is faster than the size of the answer finds an empty
    // context.
    while (!/"input_tokens": [1-9]/.test((await call('context', { action: 'status' })).output));
    await call('ledger_append', ENTRY);
  }
  const result = knows ? 'Both halves are measured.' : 'One half is measured.';
  say(result, knows ? 100 : SIZE_2);
  event('stream_message', { type: 'result', session_id, is_error: false, result });
  event('turn_completed', { session_id, is_error: false, result_text: result });
  event('state_changed', { to: 'Idle' });
});
"#;

/// An entry of the ledger that asks for another turn.
fn entry(next_step: &str) -> Value {
    json!({"task_id": "measure", "title": "Measure it", "status": "in_progress", "text": "One half is done.",
        "next_step": next_step, "continue_after_turn": true})
}

/// One answer of a model over an API to a request of `input_tokens`.
fn answer(text: &str, input_tokens: u64, call: Option<(&str, Value)>) -> Vec<ModelEvent> {
    let usage = ModelEvent::Usage { usage: TokenUsage { input_tokens, ..Default::default() } };
    let call = call.map(|(name, input)| ModelEvent::ToolCall { call_id: CallId::new(text), name: name.into(), input });
    [ModelEvent::TextDelta { text: text.into() }, usage].into_iter().chain(call).collect()
}

/// A session on one channel. The context is high when the first turn writes to the ledger, and has `end` tokens when that
/// turn is over.
struct Work {
    channels: Channels,
    channel: Channel,
    sid: String,
    dir: PathBuf,
    high: u64,
    end: u64,
}

impl Work {
    async fn new(channel: Channel, end_percent: u64) -> Self {
        let channels = Channels::new().await;
        let sid = channels.open_with(channel, "continuation", true).await;
        let (provider, model) = model_of(channel).split_once('/').unwrap();
        // The end of a name of AGY is the effort.
        let model = model.trim_end_matches("-low");
        let window = channels.f.service.registry.resolve_context_window(provider, model).tokens;
        let dir = channels.f._dir.path().join("model");
        Self { channels, channel, sid, dir, high: window * 70 / 100, end: window * end_percent / 100 }
    }

    /// The model does one half of the work in the first turn and asks for another one. That does the rest.
    fn script(&self) {
        let Self { high, end, .. } = *self;
        match self.channel {
            ClaudeSdk | ClaudeInteractive => {
                let script = MODEL.replace("ENTRY", &entry(NEXT).to_string());
                let script = script.replace("SIZE_1", &high.to_string()).replace("SIZE_2", &end.to_string());
                self.channels.use_script(self.channel, &self.dir, &script);
            }
            AgyCli => {
                let usage =
                    json!({"input_tokens": high, "output_tokens": 3, "cache_read_tokens": 0, "thinking_tokens": 1});
                let says = json!({"event": "step_update", "step_update": {"step_type": "agent_response", "state": "DONE",
                    "step_index": 0, "text_delta": OLD, "usage": usage}});
                let agy = &self.channels.agy;
                agy.push(vec![agy_init_line("first"), says.to_string()], Duration::from_secs(120));
                agy.push(vec![agy_init_line("second"), agy_result_line("second", ALL)], Duration::ZERO);
            }
            AgyGateway => {
                let call = json!({"functionCall": {"id": "ledger", "name": "ledger_append", "args": entry(NEXT)}});
                self.channels.gateway_says.lock().unwrap().extend([
                    gateway_answer(json!([{"text": OLD}, call]), high),
                    gateway_answer(json!([{"text": HALF}]), end),
                    gateway_answer(json!([{"text": ALL}]), 100),
                ]);
            }
            _ => self.channels.f.model.scripts.lock().unwrap().extend([
                answer(OLD, high, Some(("ledger_append", entry(NEXT)))),
                answer(HALF, end, None),
                answer(ALL, 100, None),
            ]),
        }
    }

    async fn send(&self, id: &str, text: &str) {
        let f = &self.channels.f;
        let turn = json!({"session_id": self.sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
        f.service.turn_send(&f.admin, command(id, turn)).await.unwrap();
    }

    /// Runs the first turn until the service says that the session goes on.
    async fn first_turn(&self) {
        let Channels { f, agy, .. } = &self.channels;
        self.send("first", "Measure both halves.").await;
        if self.channel == AgyCli {
            f.until("the first answer", || !f.events(&self.sid, "context.usage").is_empty()).await;
            let env = agy.env.lock().unwrap()[0].clone();
            let saved = call_tool(&env, "ledger_append", entry(NEXT)).await;
            assert_eq!(saved["ok"], true, "{saved}");
            let usage = json!({"input_tokens": self.end, "output_tokens": 3, "thinking_tokens": 1});
            let result = json!({"conversation_id": "first", "status": "SUCCESS", "response": HALF, "usage": usage});
            agy.ends_with(0, json!({"event": "result", "result": result}).to_string());
        }
        self.planned(1).await;
    }

    /// Waits until the service has said `count` times that the session goes on.
    async fn planned(&self, count: usize) {
        let planned = || self.channels.f.events(&self.sid, "context.bridge_auto_handoff_planned").len() >= count;
        self.channels.f.until("the plan to go on", planned).await;
    }

    /// How many windows the actor has opened after the first one.
    fn windows(&self) -> usize {
        let opened = self.channels.f.events(&self.sid, "context.activated");
        opened.iter().filter(|window| window["reason"] == "skeletal_handoff").count()
    }

    fn succeeded(&self) -> usize {
        self.channels.f.events(&self.sid, "run.finished").iter().filter(|run| run["status"] == "succeeded").count()
    }

    fn last_got(&self) -> String {
        self.channels.last_got(self.channel, &self.dir)
    }
}

/// After an end at 70 % the continuation opens the window. After one at 85 % the first turn has left its full window
/// itself.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_asks_for_it_goes_on_in_a_new_window_on_every_channel() {
    let goes_on = |(channel, percent)| async move {
        let work = Work::new(channel, percent).await;
        work.script();
        work.first_turn().await;
        work.channels.f.runs_finish(&work.sid, 2).await;
        let (case, got) = (format!("{channel:?} at {percent} %"), work.last_got());
        // AGY reads the summary from a file.
        let summary = usize::from(channel != AgyCli);
        for (part, times) in [(HANDOFF, 1), (AUTO_WAKE_PROMPT, 1), (OLD, summary), (IN_THE_SUMMARY, summary)] {
            assert_eq!(got.matches(part).count(), times, "{case}: {part:?} in {got}");
        }
        assert!(!work.channels.agy.last_argv().contains("--conversation"), "{case}: the old conversation goes on");
        assert!(got.contains(NEXT), "{case}: {got}");
        assert_eq!((work.windows(), work.succeeded()), (1, 2), "{case}");
        assert_eq!(new_window::said(&work.channels.f, &work.sid).last().unwrap(), ALL, "{case}");
        work.channels.gateway.abort();
    };
    // Each of them leaves the user five seconds to say something. So they run at the same time.
    let cases = OTHERS.iter().flat_map(|channel| [(*channel, 70), (*channel, 85)]);
    futures_util::future::join_all(cases.map(goes_on)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_of_the_user_comes_before_the_continuation() {
    let work = Work::new(Responses, 70).await;
    let f = &work.channels.f;
    work.script();
    work.first_turn().await;
    work.send("second", "Stop here.").await;
    let cancelled = || f.events(&work.sid, "context.bridge_auto_handoff_cancelled").len() == 1;
    f.until("the news that the session does not go on", cancelled).await;
    f.runs_finish(&work.sid, 2).await;
    let got = work.last_got();
    assert!(got.contains(OLD) && got.contains("Stop here.") && !got.contains(AUTO_WAKE_PROMPT), "{got}");
    assert_eq!((work.windows(), f.events(&work.sid, "run.started").len()), (0, 2));
    work.channels.gateway.abort();
}

/// The turn that nobody typed leaves its full window after its end is stored.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continuation_that_has_done_its_step_may_ask_for_the_next_one() {
    let work = Work::new(Responses, 85).await;
    let Work { channels: Channels { f, .. }, high, end, .. } = &work;
    f.model.scripts.lock().unwrap().extend([
        answer(OLD, *high, Some(("ledger_append", entry(NEXT)))),
        answer(HALF, *end, None),
        answer("Measuring.", 100, Some(("run_code", json!({"code": "return 1;"})))),
        answer("It took two hours.", *high, Some(("ledger_append", entry("Compare the halves.")))),
        answer(ALL, *end, None),
        answer("The second half is slower.", 100, None),
    ]);
    work.first_turn().await;
    work.planned(2).await;
    f.runs_finish(&work.sid, 3).await;
    let got = work.last_got();
    for part in [HANDOFF, AUTO_WAKE_PROMPT, "It took two hours.", "ASSISTANT] It took two hours."] {
        assert_eq!(got.matches(part).count(), 1, "{part:?} in {got}");
    }
    assert!(got.contains("Compare the halves."), "{got}");
    // The service counts them, so that no chain goes on for ever.
    let wakes = f.events(&work.sid, "input.enqueued");
    let depths: Vec<_> = wakes.iter().filter_map(|input| input["notification"]["depth"].as_u64()).collect();
    assert_eq!(depths, [1, 2]);
    assert_eq!((work.windows(), work.succeeded()), (2, 3));
    work.channels.gateway.abort();
}
