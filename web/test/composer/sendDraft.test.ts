import assert from "node:assert/strict";
import { test } from "node:test";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";
import {
  acquireSendSlot,
  isSendSlotActive,
  reconcilePendingSends,
  releaseSendSlot,
} from "../../src/features/composer/pendingSends.ts";
import type { HarnessRpcClient } from "../../src/rpc/client.ts";
import { isTransientDisconnectError, sendComposerDraft } from "../../src/rpc/turn.ts";
import type { DurableEvent } from "../../src/types.ts";
import { connectedClient } from "../helpers/connectedClient.ts";

test("the text stays when sending fails and goes away when it succeeds", async () => {
  const { client, ws } = await connectedClient();
  let draft = "hello world";

  // Failure preserves draft
  const failP = sendComposerDraft(client, { session_id: "sess-1", text: draft, delivery: "queue" }, () => {
    draft = "";
  });
  const req1 = JSON.parse(ws.sent[1]);
  ws.receive({
    jsonrpc: "2.0",
    id: req1.id,
    error: { code: -32007, message: "CAPABILITY_UNSUPPORTED", data: { code_name: "CAPABILITY_UNSUPPORTED" } },
  });
  await assert.rejects(failP);
  assert.equal(draft, "hello world");

  // Success clears draft
  const okP = sendComposerDraft(
    client,
    {
      session_id: "sess-1",
      text: draft,
      delivery: "queue",
    },
    () => {
      draft = "";
    },
  );
  const req2 = JSON.parse(ws.sent[2]);
  ws.receive({
    jsonrpc: "2.0",
    id: req2.id,
    result: { input_id: "in-1", seq: "1", status: "queued", effective_at: "next_turn" },
  });
  await okP;
  assert.equal(draft, "");
  client.disconnect();
});

test("sending goes on after a short disconnect with the same command id", async () => {
  const seenIds: string[] = [];
  let calls = 0;
  const fakeClient = {
    isManuallyDisconnected: false,
    mutate: async (_method: string, _params: Record<string, unknown>, opts?: { commandId?: string }) => {
      calls++;
      if (opts?.commandId) seenIds.push(opts.commandId);
      if (calls < 3) throw new Error("WebSocket is not open");
      return { ok: true };
    },
  } as unknown as HarnessRpcClient;

  let cleared = false;
  let waited = 0;
  const ok = await sendComposerDraft(
    fakeClient,
    { session_id: "s1", text: "hello studio v2", delivery: "queue" },
    () => {
      cleared = true;
    },
    "cmd-fixed-id",
    {
      maxMs: 10_000,
      sleep: async () => {},
      onWaiting: () => {
        waited++;
      },
    },
  );
  assert.equal(ok, true);
  assert.equal(cleared, true);
  assert.equal(calls, 3);
  assert.equal(waited, 2);
  assert.deepEqual(seenIds, ["cmd-fixed-id", "cmd-fixed-id", "cmd-fixed-id"]);
  assert.equal(isTransientDisconnectError(new Error("WebSocket is not open")), true);
  assert.equal(isTransientDisconnectError(new Error("invalid params")), false);
});

test("sending does not go on after the user disconnected", async () => {
  let calls = 0;
  const fakeClient = {
    isManuallyDisconnected: true,
    mutate: async () => {
      calls++;
      throw new Error("WebSocket is not open");
    },
  } as unknown as HarnessRpcClient;

  await assert.rejects(
    () =>
      sendComposerDraft(fakeClient, { session_id: "s1", text: "bye", delivery: "queue" }, () => {}, "cmd-manual-disc", {
        maxMs: 5000,
        sleep: async () => {},
      }),
    /WebSocket is not open/,
  );
  assert.equal(calls, 1);
});

test("one message per session is on its way, and sessions do not wait for each other", () => {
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

test("a message whose answer was lost is found again by device and command, and a newer text stays", () => {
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
