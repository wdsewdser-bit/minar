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

/// The Claude bridge is tested where it answers a tool call. No image reaches the command line of AGY.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_result_goes_as_pictures_on_every_channel_to_the_chosen_models() {
    const LINE: &str = "let total = first_part + second_part;";
    let channels = Channels::new().await;
    let f = &channels.f;
    let program = json!({"code": format!("for (let n = 0; n < 400; n++) console.log({LINE:?});")});
    for channel in [AgyGateway, Anthropic, Responses, Chat, ChatGpt] {
        for chosen in [true, false] {
            let sid = channels.open(channel, &format!("pictures-{chosen}"), false).await;
            let models: &[&str] = if chosen { &["claude-opus-5-5", "gemini-4-hydrogen"] } else { &["claude-opus-5-6"] };
            let styles = json!({"claude-opus-5-5": "roomy"});
            let patch = json!({"text_pictures": true, "text_picture_models": models, "text_picture_styles": styles});
            let patch = json!({"scope": "session", "id": sid, "patch": patch});
            f.service.features_set(&f.admin, command(&format!("{sid}-on"), patch)).await.unwrap();
            if channel == AgyGateway {
                let call = json!({"functionCall": {"id": "look", "name": "run_code", "args": program}});
                channels.gateway_says.lock().unwrap().push_back(gateway_answer(json!([call]), 9));
            } else {
                let call = ModelEvent::ToolCall {
                    call_id: CallId::new("look"),
                    name: "run_code".into(),
                    input: program.clone(),
                };
                let answer = vec![ModelEvent::TextDelta { text: "Fine.".into() }];
                f.model.scripts.lock().unwrap().extend([vec![call], answer]);
            }
            let turn =
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "Look."}]});
            f.service.turn_send(&f.admin, command(&format!("{sid}-turn"), turn)).await.unwrap();
            f.runs_finish(&sid, 1).await;

            let (pictures, beside) = if channel == AgyGateway {
                let got = channels.last_got(channel, Path::new(""));
                (got.matches("\"image/png\"").count(), got)
            } else {
                let requests = f.model.requests.lock().unwrap();
                let blocks = requests.last().unwrap().messages.iter().flat_map(|message| message.blocks.clone());
                let mut result = blocks.filter_map(|block| match block {
                    Block::ToolResult { content, images, .. } => Some((content, images)),
                    _ => None,
                });
                let (content, images) = result.next_back().unwrap();
                assert!(content.contains(LINE), "{channel:?}: an address that refuses pictures needs the text");
                assert!(
                    images.first().is_none_or(|page| page.height == 45 * 16),
                    "{channel:?}: not in the chosen style"
                );
                let drawn =
                    images.first().and_then(|image| image.drawn.as_deref()).map_or(&content, |drawn| &drawn.above);
                (images.len(), drawn.to_owned())
            };
            assert_eq!(pictures > 0, chosen, "{channel:?}");
            // The gateway got the call as well, which has the line once.
            assert_eq!(beside.matches(LINE).count() > 1, !chosen, "{channel:?}");
            assert_eq!(beside.contains(crate::text_picture::RESULT_NOTE), chosen, "{channel:?}");
        }
    }
    channels.gateway.abort();
}
