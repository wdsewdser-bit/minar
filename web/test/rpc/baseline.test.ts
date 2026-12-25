import assert from "node:assert/strict";
import { test } from "node:test";
import { BaselineAssembler } from "../../src/rpc/baseline.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { connectedClient } from "../helpers/connectedClient.ts";
import { orderedEvent } from "../helpers/events.ts";
import type { FakeSocket } from "../helpers/fakeSocket.ts";

test("a baseline is applied once all chunks and the sync mark arrived; a lost connection drops an unfinished one", () => {
  const assembler = new BaselineAssembler();

  // Push chunk 1 (final) before chunk 0
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "10",
    chunk_index: "1",
    complete: true,
    timeline: [orderedEvent("10", "2", "session.changed", { patch: { title: "Updated" } })],
    live_blocks: [{ session_id: "sess-1", message_id: "m-live", rev: "4", text: "streaming..." }],
  });
  assert.equal(assembler.isReady(), false);

  // Synced arrives before chunk 0
  assembler.markSynced("sub-1", "10");
  assert.equal(assembler.isReady(), false);

  // Chunk 0 arrives -> now complete!
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "10",
    chunk_index: "0",
    complete: false,
    timeline: [orderedEvent("5", "1", "session.created", { title: "Init", baseline_tier: "low", active_tier: "low" })],
    live_blocks: [],
  });
  assert.equal(assembler.isReady(), true);

  const merged = assembler.commit();
  assert.equal(merged.cutGseq, "10");
  assert.equal(merged.timeline.length, 2);
  assert.equal(merged.timeline[0].gseq, "5");
  assert.equal(merged.timeline[1].gseq, "10");
  assert.equal(merged.liveBlocks.length, 1);
  assert.equal(merged.liveBlocks[0].message_id, "m-live");

  // Partial baseline is discarded on disconnect
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "11",
    chunk_index: "0",
    complete: false,
    timeline: [],
    live_blocks: [],
  });
  assert.equal(assembler.hasPartial(), true);
  assembler.discard();
  assert.equal(assembler.hasPartial(), false);
});

test("a reconnect during the first baseline keeps the stored chunk and commits exactly once", async () => {
  const commits: string[][] = [];
  const { client, ws, sockets } = await connectedClient(
    { capabilities: { methods: [], baseline_resume_v1: true } },
    (note) => {
      if (note.type === "baseline.commit") commits.push(note.baseline.timeline.map((e) => e.event_id));
    },
  );
  const cut = { subscription_key: "s", cut_gseq: "20" };
  const accept = (socket: FakeSocket) => socket.receive({ id: JSON.parse(socket.sent.at(-1)!).id, result: cut });
  const first = client.subscribe(["sess-1"]);
  accept(ws);
  await first;
  ws.receive({
    method: "subscription.snapshot",
    params: {
      ...cut,
      chunk_index: "0",
      complete: false,
      timeline: [orderedEvent("10", "1", "input.enqueued", { input_id: "a" })],
      live_blocks: [],
      baseline_checkpoint: "opaque",
    },
  });
  ws.close(1006);
  assert.deepEqual(commits, []);
  const failedRetry = client.connect();
  const transient = sockets.at(-1)!;
  transient.open();
  transient.close(1006);
  await assert.rejects(failedRetry, /before initialize/);
  const reconnect = async () => {
    const connected = client.connect();
    const replacement = sockets.at(-1)!;
    replacement.open();
    replacement.receive({
      id: JSON.parse(replacement.sent[0]).id,
      result: { log_epoch: "epoch-1", capabilities: { methods: [], baseline_resume_v1: true } },
    });
    await connected;
    return replacement;
  };
  (await reconnect()).close(1006); // Initialization succeeded; catalog/bootstrap did not.
  const replacement = await reconnect();
  const continued = client.subscribe(["sess-1"]);
  assert.equal(JSON.parse(replacement.sent.at(-1)!).params.baseline_checkpoint, "opaque");
  accept(replacement);
  await continued;
  replacement.receive({
    method: "subscription.snapshot",
    params: {
      ...cut,
      chunk_index: "1",
      complete: true,
      timeline: [orderedEvent("20", "2", "message.finalized", { message_id: "b" })],
      live_blocks: [],
    },
  });
  replacement.receive({ method: "subscription.synced", params: { subscription_key: "s", gseq: "20" } });
  assert.deepEqual(commits, [["evt-10", "evt-20"]]);
  assert.equal(client.appliedCursor?.gseq, "20");
  client.disconnect();
});

test("a chunk sent twice changes nothing, and a missing one keeps the client waiting", () => {
  const assembler = new BaselineAssembler();
  const c0 = {
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "0",
    complete: false,
    timeline: [orderedEvent("10", "1", "session.created", { title: "A" })],
    live_blocks: [],
  };
  const c2 = {
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "2",
    complete: true,
    timeline: [orderedEvent("20", "3", "session.changed", { patch: { title: "C" } })],
    live_blocks: [],
  };

  assembler.pushChunk(c0);
  // Duplicate chunk 0
  assembler.pushChunk(c0);
  assembler.pushChunk(c2);
  assembler.markSynced("sub-1", "20");

  // Middle chunk 1 is missing -> must NOT be ready
  assert.equal(assembler.isReady(), false);

  // Now chunk 1 arrives
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "1",
    complete: false,
    timeline: [orderedEvent("15", "2", "session.changed", { patch: { title: "B" } })],
    live_blocks: [],
  });
  assert.equal(assembler.isReady(), true);

  const merged = assembler.commit();
  assert.equal(merged.timeline.length, 3);
  assert.deepEqual(
    merged.timeline.map((e) => e.gseq),
    ["10", "15", "20"],
  );
});

test("another event log skips the resume and asks for a baseline", async () => {
  const { client, ws } = await connectedClient({ log_epoch: "epoch-2" });
  client.feed.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

  const subP = client.subscribe(["sess-1"], true);
  const req1 = JSON.parse(ws.sent[1]);
  assert.equal(req1.params.mode, "baseline");
  assert.equal(req1.params.cursor, undefined);
  ws.receive({
    jsonrpc: "2.0",
    id: req1.id,
    result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "1" },
  });
  await subP;
  client.disconnect();
});

test("a refused subscription does not leave the client waiting", async () => {
  const { client, ws } = await connectedClient({ log_epoch: "e1" });
  const sub = client.subscribe(["sess-1"], true);
  const req = JSON.parse(ws.sent[1]);
  ws.receive({
    jsonrpc: "2.0",
    id: req.id,
    error: { code: -32602, message: "bad", data: { code_name: "INVALID_PARAMS" } },
  });
  await assert.rejects(sub);
  assert.equal((client as any).feed.subscribePhase, "idle");
});

for (const syncedFirst of [true, false])
  test("failed baseline cannot advance or resolve timeline: synced first=" + syncedFirst, () => {
    const client = new HarnessRpcClient({
      url: "ws://localhost",
      onNotification(note) {
        if (note.type === "baseline.commit") throw new Error("not applied");
      },
    });
    let resolved = false;
    Object.assign(client, {
      activeSubscribeMode: "baseline",
      subscribePhase: "baseline_pending",
      timelineSync: {
        resolve: () => {
          resolved = true;
        },
      },
    });
    const synced = { method: "subscription.synced", params: { subscription_key: "k", gseq: "2", log_epoch: "e" } };
    const chunk = {
      method: "subscription.snapshot",
      params: { subscription_key: "k", cut_gseq: "2", chunk_index: "0", complete: true, timeline: [], live_blocks: [] },
    };
    client.handleRawMessage(JSON.stringify(syncedFirst ? synced : chunk));
    assert.throws(() => client.handleRawMessage(JSON.stringify(syncedFirst ? chunk : synced)), /not applied/);
    assert.equal(client.appliedCursor, null);
    assert.equal(resolved, false);
  });
