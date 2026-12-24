import assert from "node:assert/strict";
import { test } from "node:test";
import { modelMismatch } from "../../src/features/providers/providerStatus.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";

test("another model than the chosen one is marked, live and on replay", () => {
  let s = createInitialState();
  const event = {
    event_id: "e",
    stream_id: "s",
    seq: "1",
    gseq: "1",
    type: "message.finalized",
    event_version: 1,
    at_ms: 0,
    data: {
      message_id: "a",
      role: "assistant",
      text: "hello",
      selected_model: "claude-haiku-5-5",
      actual_model: "claude-haiku-4-5",
      reasoning: "think",
    },
  };
  s = reduceState(s, { type: "event.received", event });
  const m = s.sessions.s.messages[0];
  assert(modelMismatch(m.selectedModel, m.actualModel));
  assert.equal(m.reasoning, "think");
  assert.equal(modelMismatch("claude-haiku-5-5", "claude-haiku-5-5"), false);
  assert.equal(modelMismatch("haiku", "claude-haiku-5-5"), false);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-neon-high"), false);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-neon-low"), false);
  assert.equal(modelMismatch("gemini-4-neon-low", "gemini-4-neon-high"), true);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-carbon-high"), true);
  assert.equal(modelMismatch(undefined, undefined), false);
});
