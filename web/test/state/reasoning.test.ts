import assert from "node:assert/strict";
import { test } from "node:test";
import { buildChildSessionView } from "../../src/features/subagents/childView.ts";
import { copyMessageText } from "../../src/features/timeline/copyMessage.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

test("loaded thinking survives a replay", () => {
  const finalized: DurableEvent = {
    event_id: "evt-fin-1",
    stream_id: "s1",
    seq: "2",
    gseq: "2",
    at_ms: 1000,
    type: "message.finalized",
    run_id: "r1",
    data: {
      message_id: "m1",
      role: "assistant",
      text: "final answer",
      content_deferred: false,
      reasoning: "short preview...",
      reasoning_deferred: true,
    },
  };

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

  state = reduceState(state, {
    type: "session.replay",
    baseline: {
      sessionIds: ["s1"],
      sessions: [
        { session_id: "s1", title: "S1", last_seq: "2", active_run_id: null, created_at_ms: 1000, updated_at_ms: 1000 },
      ],
      timeline: [finalized],
      liveBlocks: [],
    },
  });
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m1");
  assert.equal(msg?.reasoning, "full reasoning text loaded in chunks");
  assert.equal(msg?.reasoningDeferred, false);
});

test("the thinking of a subagent that is not loaded yet is marked", () => {
  const events: DurableEvent[] = [
    {
      event_id: "e1",
      stream_id: "child-1",
      seq: "1",
      gseq: "1",
      at_ms: 100,
      type: "message.finalized",
      data: {
        message_id: "cm1",
        role: "assistant",
        text: "done",
        reasoning: "preview reasoning...",
        reasoning_deferred: true,
      },
    },
  ];
  const v1 = buildChildSessionView(events);
  assert.equal(v1.reasoningText, "preview reasoning...");
  assert.equal(v1.reasoningDeferred, true);
});

test("a text and its thinking are loaded independently", async () => {
  const finalized: DurableEvent = {
    event_id: "evt-fin-both",
    stream_id: "s1",
    seq: "3",
    gseq: "3",
    at_ms: 2000,
    type: "message.finalized",
    run_id: "r2",
    data: {
      message_id: "m2",
      role: "assistant",
      text: "text preview...",
      content_deferred: true,
      reasoning: "reasoning preview...",
      reasoning_deferred: true,
    },
  };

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
  assert.match(feedback, /已复制完整正文/);
  msg = state.sessions.s1?.messages.find((m) => m.message_id === "m2");
  assert.equal(msg?.contentDeferred, false);
  assert.equal(msg?.reasoning, "full reasoning");
});
