import assert from "node:assert/strict";
import { test } from "node:test";
import { buildChildSessionView } from "../../src/features/subagents/childView.ts";
import { copyMessageText } from "../../src/features/timeline/copyMessage.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { baselineCommit, s1Event, streamEvent } from "../helpers/events.ts";

test("loaded thinking survives a replay", () => {
  const finalized = s1Event(2, "message.finalized", {
    message_id: "m1",
    role: "assistant",
    text: "final answer",
    content_deferred: false,
    reasoning: "short preview...",
    reasoning_deferred: true,
  });

  let state = createInitialState();
  state = reduceState(state, { type: "event.received", event: finalized });
  let msg = state.sessions.s1?.messages.find((m) => m.message_id === "m1");
  assert.equal(msg?.reasoning, "short preview...");
  assert.equal(msg?.reasoningDeferred, true);
  assert.equal(msg?.contentDeferred, false);

  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "s1",
    messageId: "m1",
    text: "full reasoning text loaded in chunks",
    field: "reasoning",
  });
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m1");
  assert.equal(msg?.reasoning, "full reasoning text loaded in chunks");
  assert.equal(msg?.reasoningDeferred, false);
  assert.equal(msg?.text, "final answer");

  state = reduceState(state, baselineCommit([finalized]));
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m1");
  assert.equal(msg?.reasoning, "full reasoning text loaded in chunks");
  assert.equal(msg?.reasoningDeferred, false);
});

test("the thinking of a subagent that is not loaded yet is marked", () => {
  const finalized = streamEvent(1, "child-1", "message.finalized", {
    message_id: "cm1",
    role: "assistant",
    text: "done",
    reasoning: "preview reasoning...",
    reasoning_deferred: true,
  });
  const v1 = buildChildSessionView([finalized]);
  assert.equal(v1.reasoningText, "preview reasoning...");
  assert.equal(v1.reasoningDeferred, true);
});

test("a text and its thinking are loaded independently", async () => {
  const finalized = s1Event(3, "message.finalized", {
    message_id: "m2",
    role: "assistant",
    text: "text preview...",
    content_deferred: true,
    reasoning: "reasoning preview...",
    reasoning_deferred: true,
  });

  let state = createInitialState();
  state = reduceState(state, { type: "event.received", event: finalized });
  let msg = state.sessions.s1?.messages.find((m) => m.message_id === "m2");
  assert.equal(msg?.contentDeferred, true);
  assert.equal(msg?.reasoningDeferred, true);

  // Loading reasoning does not clear contentDeferred, and copyMessageText loads full text cleanly.
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "s1",
    messageId: "m2",
    text: "full reasoning",
    field: "reasoning",
  });
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m2");
  assert.equal(msg?.reasoningDeferred, false);
  assert.equal(msg?.contentDeferred, true);

  let copied = "";
  const feedback = await copyMessageText({
    deferred: () => !!state.sessions.s1?.messages.find((m) => m.message_id === "m2")?.contentDeferred,
    text: () => state.sessions.s1?.messages.find((m) => m.message_id === "m2")?.text ?? "",
    loadFull: async () => {
      state = reduceState(state, {
        type: "message.content.loaded",
        sessionId: "s1",
        messageId: "m2",
        text: "full answer text",
      });
    },
    write: async (txt) => {
      copied = txt;
      return true;
    },
  });
  assert.equal(copied, "full answer text");
  assert.match(feedback, /The full text is on the clipboard/);
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m2");
  assert.equal(msg?.contentDeferred, false);
  assert.equal(msg?.reasoning, "full reasoning");
});
