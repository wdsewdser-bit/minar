//! The rule that the user confirmed for a session reaches its model on every channel.

use super::*;

const FIRST: &str = "Never touch the changelog.";
const SECOND: &str = "Read only from now on.";
const WITHDRAWN: &str = "no longer applies";

/// A Claude bridge that answers every turn and writes down what it got. On request it opens a new window first.
const MODEL: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
let session_id = 'native-' + process.pid;
readline.createInterface({ input: process.stdin }).on('line', line => {
  const { id, op, params = {} } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op !== 'send_turn') return;
  const turn = JSON.stringify(params);
  fs.appendFileSync(new URL('turns.jsonl', import.meta.url), turn + '\n');
  if (turn.includes('Open a window.')) event('window_handoff', { session_id: session_id += '-next' });
  const message = { id: 'answer', content: [{ type: 'text', text: 'ok' }], usage: { input_tokens: 90, output_tokens: 3 } };
  event('stream_message', { type: 'assistant', session_id, uuid: 'answer', message });
  event('stream_message', { type: 'result', session_id, is_error: false, result: 'ok' });
  event('turn_completed', { session_id, is_error: false, result_text: 'ok' });
  event('state_changed', { to: 'Idle' });
});
"#;

/// A session on one channel, and where the bridge of Claude writes down its turns.
struct Session<'a> {
    channels: &'a Channels,
    channel: Channel,
    sid: String,
    turns: PathBuf,
}

impl<'a> Session<'a> {
    async fn open(channels: &'a Channels, channel: Channel) -> Self {
        let dir = channels.f._dir.path().join(format!("rule-{channel:?}"));
        if matches!(channel, ClaudeSdk | ClaudeInteractive) {
            channels.use_script(channel, &dir, MODEL);
        }
        let sid = channels.open(channel, "rule", false).await;
        Self { channels, channel, sid, turns: dir.join("turns.jsonl") }
    }

    /// The user confirms a rule, or withdraws it. That is possible only while nothing runs.
    async fn confirm(&self, rule: Option<&str>) {
        let f = &self.channels.f;
        let confirmed = async {
            for attempt in 0.. {
                let patch = json!({"session_constraint": {"text": rule, "confirmed": true}});
                let seq = f.seq(&self.sid);
                let update = json!({"session_id": self.sid, "expected_seq": seq, "patch": patch});
                let update = command(&format!("{}-rule-{seq}-{attempt}", self.sid), update);
                if f.service.session_update(&f.admin, update).await.is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), confirmed).await.expect("the rule was refused");
    }

    /// Runs a turn and returns all that its model got.
    async fn got(&self, text: &str) -> String {
        let Channels { f, agy, gateway_got, .. } = self.channels;
        if self.channel == AgyCli {
            agy.push(vec![agy_init_line(&self.sid), agy_result_line(&self.sid, "ok")], Duration::ZERO);
        }
        let turns = f.events(&self.sid, "run.finished").len();
        let turn = json!({"session_id": self.sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]});
        f.service.turn_send(&f.admin, command(&format!("{}-{turns}", self.sid), turn)).await.unwrap();
        f.runs_finish(&self.sid, turns + 1).await;
        assert_eq!(f.events(&self.sid, "run.finished")[turns]["status"], "succeeded", "{:?}: {text}", self.channel);
        match self.channel {
            ClaudeSdk | ClaudeInteractive => {
                std::fs::read_to_string(&self.turns).unwrap().lines().last().unwrap().to_owned()
            }
            AgyCli => agy.stdin.lock().unwrap().last().unwrap().clone(),
            AgyGateway => gateway_got.lock().unwrap().last().unwrap().clone(),
            _ => serde_json::to_string(f.model.requests.lock().unwrap().last().unwrap()).unwrap(),
        }
    }
}

fn found(got: &str) -> [usize; 3] {
    [FIRST, SECOND, WITHDRAWN].map(|text| got.matches(text).count())
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rule_of_a_session_reaches_the_model_of_every_channel() {
    let channels = Channels::new().await;
    for channel in std::iter::once(&ClaudeSdk).chain(OTHERS).copied() {
        let session = Session::open(&channels, channel).await;
        assert_eq!(found(&session.got("one").await), [0, 0, 0], "{channel:?}: no rule");
        // An API request has the whole conversation in it. A client keeps it, so it is told only what it does not know.
        let again = usize::from(!matches!(channel, ClaudeSdk | ClaudeInteractive | AgyCli));
        session.confirm(Some(FIRST)).await;
        assert_eq!(found(&session.got("two").await), [1, 0, 0], "{channel:?}: a new rule");
        assert_eq!(found(&session.got("three").await), [again, 0, 0], "{channel:?}: the same rule");
        session.confirm(Some(SECOND)).await;
        assert_eq!(found(&session.got("four").await), [0, 1, 0], "{channel:?}: another rule");
        session.confirm(None).await;
        assert_eq!(found(&session.got("five").await), [0, 0, 1 - again], "{channel:?}: the rule is withdrawn");
        assert_eq!(found(&session.got("six").await), [0, 0, 0], "{channel:?}: no rule any more");
    }
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_that_the_client_lost_is_told_the_rule_again() {
    let channels = Channels::new().await;
    let session = Session::open(&channels, ClaudeSdk).await;
    session.confirm(Some(FIRST)).await;
    assert_eq!(found(&session.got("one").await), [1, 0, 0]);
    // Harness asks a new process for the conversation of the old one. It answers in another.
    channels.use_script(ClaudeSdk, session.turns.parent().unwrap(), MODEL);
    assert_eq!(found(&session.got("two").await), [0, 0, 0]);
    let lost = |warning: &Value| warning["code"] == "BACKEND_CONTEXT_RESET";
    assert!(channels.f.events(&session.sid, "provider.warning").iter().any(lost));
    assert_eq!(found(&session.got("three").await), [1, 0, 0]);
    assert_eq!(found(&session.got("four").await), [0, 0, 0]);
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_the_bridge_opened_knows_the_rule_from_its_first_message() {
    let channels = Channels::new().await;
    let session = Session::open(&channels, ClaudeSdk).await;
    session.confirm(Some(FIRST)).await;
    assert_eq!(found(&session.got("one").await), [1, 0, 0]);
    assert_eq!(found(&session.got("Open a window.").await), [0, 0, 0]);
    assert_eq!(found(&session.got("three").await), [0, 0, 0]);
    channels.gateway.abort();
}
