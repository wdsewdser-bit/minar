//! Where the model of each channel sees an image. Nothing may be lost without a word, and no turn may fail for it.

use super::*;
use crate::attachments::validate_model;

/// A Claude bridge that answers every turn.
const MODEL: &str = r#"
import readline from 'node:readline';
const emit = message => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
readline.createInterface({ input: process.stdin }).on('line', line => {
  const { id, op } = JSON.parse(line);
  const sdk = { available: true, resume_session_at_supported: true };
  const selfcheck = { sdk, cli: { available: true }, preferred_transport: 'sdk', warnings: [] };
  emit({ type: 'response', id, ok: true, result: op === 'initialize' ? { state: 'Idle', selfcheck } : { accepted: true } });
  if (op !== 'send_turn') return;
  const usage = { input_tokens: 9, output_tokens: 3 };
  const message = { id: 'answer', content: [{ type: 'text', text: 'Fine.' }], usage };
  event('stream_message', { type: 'assistant', session_id: 'native', uuid: 'answer', message });
  event('stream_message', { type: 'result', session_id: 'native', is_error: false, result: 'Fine.' });
  event('turn_completed', { session_id: 'native', is_error: false, result_text: 'Fine.' });
  event('state_changed', { to: 'Idle' });
});
"#;

/// The start of a PNG file with one pixel. Nobody decodes it here.
const PNG: [u8; 24] = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1];

/// A turn whose user attaches an image.
fn with_image(f: &Fixture, sid: &str) -> Value {
    let image =
        f.service.store.put_attachment(sid, &format!("att_{sid}"), "p.png", "image/png", &PNG, auth::now_ms()).unwrap();
    json!({"session_id": sid, "skip_prefetch": true, "attachments": [image.id], "content": [{"type": "text", "text": "Look."}]})
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_of_the_user_is_sent_skipped_or_refused_before_the_turn() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in [ClaudeSdk].iter().chain(OTHERS).copied() {
        if matches!(channel, ClaudeSdk | ClaudeInteractive) {
            channels.use_claude(channel);
        }
        let sid = channels.open(channel, "image", false).await;
        let turn = with_image(f, &sid);
        let (blocks, _) = crate::attachments::resolve(&f.service.store, &sid, &turn, auth::now_ms()).unwrap();
        let handle = f.service.ensure_session(&sid).unwrap();
        let delivery = validate_model(&f.service, &handle, &sid, None, None, &blocks).await;
        match channel {
            ClaudeInteractive => {
                assert!(delivery.unwrap_err().message.contains("CHANNEL_VISION_UNSUPPORTED"));
                let refused = f.service.turn_send(&f.admin, command("refused", turn)).await.unwrap_err();
                assert!(refused.message.contains("CHANNEL_VISION_UNSUPPORTED"), "{}", refused.message);
                assert!(f.events(&sid, "input.enqueued").is_empty() && f.events(&sid, "run.started").is_empty());
            }
            AgyCli => assert_eq!(delivery.unwrap(), "skipped"),
            _ => assert_eq!(delivery.unwrap(), "sent", "{channel:?}"),
        }
    }
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_image_does_not_keep_a_session_off_the_command_line_of_claude() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let bridge = channels.use_script(ClaudeInteractive, f._dir.path(), MODEL);
    let sid = channels.open(Anthropic, "old-image", false).await;
    f.service.turn_send(&f.admin, command("first", with_image(f, &sid))).await.unwrap();
    f.runs_finish(&sid, 1).await;

    let turn = json!({"session_id": sid, "skip_prefetch": true, "model_override": "claude/claude-opus-5-5",
        "content": [{"type": "text", "text": "Go on."}]});
    f.service.turn_send(&f.admin, command("second", turn)).await.unwrap();
    f.runs_finish(&sid, 2).await;
    bridge.shutdown(Duration::from_secs(2)).await;
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[1]["status"], "succeeded", "{finished:?}");
    let warnings = f.events(&sid, "provider.warning");
    assert_eq!(warnings.iter().filter(|w| w["code"] == "CLAUDE_IMAGES_SKIPPED").count(), 1, "{warnings:?}");
    channels.gateway.abort();
}
