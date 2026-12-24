import assert from "node:assert/strict";
import test from "node:test";
import { acquireSendSlot, isSendSlotActive, releaseSendSlot } from "../src/features/composer/pendingSends.ts";
import {
  ANODE_DEFAULT_SERVER,
  isMcpDraftDirty,
  validateAndBuildMcpConfig,
} from "../src/features/settings/cards/mcp.ts";
import { buildChildSessionView } from "../src/features/subagents/childView.ts";
import { trapFocusTarget } from "../src/lib/focusTrap.ts";
import type { McpConfig } from "../src/rpc/wire.ts";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState } from "../src/state/selectors.ts";
import type { DurableEvent } from "../src/types.ts";

test("1. MCP validation rejects invalid raw env/args instead of sending stale draft, and dirty check detects edits", () => {
  const saved: McpConfig = { servers: { anode: { ...ANODE_DEFAULT_SERVER } } };
  const draft = structuredClone(saved);

  const invalidEnv = validateAndBuildMcpConfig(draft, { anode: { env: "{bad json" } });
  assert.equal(invalidEnv.ok, false);
  if (!invalidEnv.ok) assert.match(invalidEnv.error, /环境变量无效/);

  const invalidArgs = validateAndBuildMcpConfig(draft, { anode: { args: '["unclosed' } });
  assert.equal(invalidArgs.ok, false);
  if (!invalidArgs.ok) assert.match(invalidArgs.error, /参数无效/);

  const valid = validateAndBuildMcpConfig(draft, { anode: { args: '["mcp","--fast"]', env: '{"A":"1"}' } });
  assert.equal(valid.ok, true);
  if (valid.ok) {
    assert.deepEqual(valid.config.servers.anode.args, ["mcp", "--fast"]);
    assert.deepEqual(valid.config.servers.anode.env, { A: "1" });
  }

  assert.equal(isMcpDraftDirty(saved, draft, {}), false);
  assert.equal(isMcpDraftDirty(saved, draft, { anode: { env: "{bad" } }), true);
  const edited = structuredClone(saved);
  edited.servers.anode.command = "custom-anode";
  assert.equal(isMcpDraftDirty(saved, edited, {}), true);
  assert.equal(isMcpDraftDirty(saved, draft, {}, { name: "srv", command: "", args: "", env: "{}", allow: "" }), true);
});

test("2. In-flight send slots are isolated per session while blocking duplicate sends in the same session", () => {
  let slots: Record<string, number> = {};
  slots = acquireSendSlot(slots, "sess-A");
  assert.equal(isSendSlotActive(slots, "sess-A"), true);
  assert.equal(isSendSlotActive(slots, "sess-B"), false);

  slots = acquireSendSlot(slots, "sess-B");
  assert.equal(isSendSlotActive(slots, "sess-A"), true);
  assert.equal(isSendSlotActive(slots, "sess-B"), true);

  slots = releaseSendSlot(slots, "sess-A");
  assert.equal(isSendSlotActive(slots, "sess-A"), false);
  assert.equal(isSendSlotActive(slots, "sess-B"), true);

  slots = releaseSendSlot(slots, "sess-B");
  assert.equal(isSendSlotActive(slots, "sess-B"), false);
});

test("5. Dialog focus trap wraps Tab from last control to first and Shift+Tab from first to last", () => {
  const input = { id: "title" };
  const cancel = { id: "cancel" };
  const confirm = { id: "confirm" };
  const focusables = [input, cancel, confirm];

  assert.equal(trapFocusTarget(focusables, confirm, false), input);
  assert.equal(trapFocusTarget(focusables, input, false), undefined);
  assert.equal(trapFocusTarget(focusables, cancel, false), undefined);

  assert.equal(trapFocusTarget(focusables, input, true), confirm);
  assert.equal(trapFocusTarget(focusables, confirm, true), undefined);

  assert.equal(trapFocusTarget(focusables, null, false), input);
  assert.equal(trapFocusTarget(focusables, null, true), confirm);
});

test("6a. stateCore tracks reasoningDeferred independently and preserves loaded reasoning across replay", () => {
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

test("6b. subagentCore propagates reasoningDeferred on child assistant message.finalized", () => {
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

import { copyMessageText } from "../src/features/timeline/copyMessage.ts";
import { logoutSession } from "../src/rpc/auth.ts";

test("4. logoutSession rejects on 503 without swallowing error so dialog stays open for retry", async () => {
  const originalFetch = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = (async () => {
    calls += 1;
    if (calls === 1) return new Response("unavailable", { status: 503 });
    return new Response("{}", { status: 200 });
  }) as typeof fetch;
  try {
    await assert.rejects(() => logoutSession("csrf-1", "http://127.0.0.1:1"), /503/);
    await logoutSession("csrf-1", "http://127.0.0.1:1");
    assert.equal(calls, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("6c. contentDeferred copy path remains intact and independent of reasoningDeferred", async () => {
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

import { ComposerDrafts } from "../src/features/composer/composerDrafts.ts";
import { reconcilePendingSends } from "../src/features/composer/pendingSends.ts";

test("3. Reconcile unconfirmedSends via (device_id, command_id) on replay and live events without clobbering newer drafts", () => {
  const drafts = new ComposerDrafts();
  drafts.set("s1", "lost ack msg");
  const d1 = drafts.capture("s1", ["att-1"]);
  drafts.set("s2", "still pending msg");
  const d2 = drafts.capture("s2", ["att-2"]);

  // User writes a brand new draft in s1 after losing ACK
  drafts.set("s1", "brand new draft");

  const pending = new Map([
    ["s1", { deviceId: "dev-1", commandId: "cmd-1", draft: d1 }],
    ["s2", { deviceId: "dev-1", commandId: "cmd-2", draft: d2 }],
  ]);

  // Non-matching device_id or command_id or missing command_id must not clear pending
  const nonMatching: DurableEvent[] = [
    {
      event_id: "e-other-dev",
      stream_id: "s1",
      seq: "1",
      gseq: "1",
      at_ms: 100,
      type: "input.enqueued",
      data: { device_id: "dev-other", command_id: "cmd-1", text: "lost ack msg" },
    },
    {
      event_id: "e-other-cmd",
      stream_id: "s1",
      seq: "2",
      gseq: "2",
      at_ms: 101,
      type: "input.enqueued",
      data: { device_id: "dev-1", command_id: "cmd-other", text: "lost ack msg" },
    },
    {
      event_id: "e-no-cmd",
      stream_id: "s2",
      seq: "1",
      gseq: "3",
      at_ms: 102,
      type: "input.enqueued",
      data: { device_id: "dev-1", text: "still pending msg" },
    },
  ];
  const r0 = reconcilePendingSends(pending, nonMatching);
  assert.equal(r0.confirmed.length, 0);
  assert.equal(r0.remaining.size, 2);

  // Replay baseline.commit matches s1 by (device_id, command_id)
  const replayEvent: DurableEvent = {
    event_id: "e-s1",
    stream_id: "s1",
    seq: "3",
    gseq: "4",
    at_ms: 200,
    type: "input.enqueued",
    data: { device_id: "dev-1", command_id: "cmd-1", text: "lost ack msg" },
  };
  const removedKeys: string[] = [];
  const r1 = reconcilePendingSends(pending, [replayEvent]);
  assert.equal(r1.confirmed.length, 1);
  assert.equal(r1.confirmed[0].sessionId, "s1");
  assert.equal(r1.remaining.has("s1"), false);
  assert.equal(r1.remaining.has("s2"), true);
  drafts.confirm(r1.confirmed[0].entry.draft, (k) => removedKeys.push(k));
  // Newer draft in s1 is preserved; only old attachment key is removed
  assert.equal(drafts.get("s1"), "brand new draft");
  assert.deepEqual(removedKeys, ["att-1"]);

  // Live event.received matches s2 and clears its unchanged draft
  const liveEvent: DurableEvent = {
    event_id: "e-s2",
    stream_id: "s2",
    seq: "2",
    gseq: "5",
    at_ms: 300,
    type: "input.enqueued",
    data: { device_id: "dev-1", command_id: "cmd-2", text: "still pending msg" },
  };
  const r2 = reconcilePendingSends(r1.remaining, [liveEvent]);
  assert.equal(r2.confirmed.length, 1);
  assert.equal(r2.remaining.size, 0);
  drafts.confirm(r2.confirmed[0].entry.draft, (k) => removedKeys.push(k));
  assert.equal(drafts.get("s2"), "");
  assert.deepEqual(removedKeys, ["att-1", "att-2"]);
});
