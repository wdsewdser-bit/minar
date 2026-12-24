import assert from "node:assert/strict";
import test from "node:test";
import { runSaveItems, saveWithSecret } from "../src/features/settings/settingsSave.ts";
import { getSessionTimelineProjection } from "../src/features/timeline/projection.ts";
import { mergeKeepalive } from "../src/features/usage/cacheKeepalive.ts";
import { createFieldDrafts } from "../src/lib/fieldDrafts.ts";
import { HarnessRpcClient } from "../src/rpc/client.ts";
import type { CacheKeepaliveConfig } from "../src/rpc/wire.ts";
import { reduceState } from "../src/state/reducer.ts";
import { backendNotices, createInitialState } from "../src/state/selectors.ts";
import type { DurableEvent } from "../src/types.ts";

test("decision key is retained on failure, cleared on success, and a newer edit survives", async () => {
  let field = "retry";
  const update = (fn: (value: string) => string) => {
    field = fn(field);
  };
  await assert.rejects(
    saveWithSecret(
      field,
      async (key) => {
        assert.equal(field, key);
        throw new Error("offline");
      },
      update,
    ),
    /offline/,
  );
  assert.equal(field, "retry");
  await saveWithSecret(
    field,
    async (key) => {
      assert.equal(key, "retry");
      field = "new";
    },
    update,
  );
  assert.equal(field, "new");
  await saveWithSecret(
    field,
    async (key) => {
      assert.equal(key, "new");
    },
    update,
  );
  assert.equal(field, "");
});

test("keepalive form keeps newer model overrides unless explicitly edited", () => {
  const before = { enabled: true, max_idle_keepalives: 2, providers: { p: 300 } } as CacheKeepaliveConfig;
  const latest = { ...before, providers: { p: 600 }, models: { p: { m: 300 } } };
  const edited = { ...before, enabled: false };
  assert.deepEqual(mergeKeepalive(latest, before, edited), { ...latest, enabled: false });
  assert.deepEqual(mergeKeepalive(latest, before, edited, "{}").providers, {});
});

test("editing one model override keeps unrelated newer values and deletions", () => {
  const before = { providers: { p: 300 }, models: { p: { a: 300, b: 600 } } } as CacheKeepaliveConfig;
  const latest = { ...before, providers: { p: 900 }, models: { p: { a: 300, c: 200 } } };
  const draft = JSON.stringify({ providers: before.providers, models: { p: { a: 120, b: 600 } } });
  const result = mergeKeepalive(latest, before, before, draft);
  assert.deepEqual(result.providers, latest.providers);
  assert.deepEqual(result.models, { p: { a: 120, c: 200 } });
});

test("field drafts only submit the latest edit; partial failure keeps just the retry", async () => {
  const fields = createFieldDrafts();
  const calls: string[] = [];
  fields.edit("win", "window", 1, 2, async () => calls.push("obsolete"));
  fields.edit("win", "window", 1, null, async () => calls.push("reset"));
  fields.edit("toggle", "enabled", false, true, async () => {
    throw new Error("offline");
  });
  assert.equal(fields.read("win", 1), null);
  assert.deepEqual(calls, []);
  const results = await runSaveItems(fields.saveItems());
  assert.deepEqual(
    results.map((r) => r.ok),
    [true, false],
  );
  assert.deepEqual(calls, ["reset"]);
  assert.deepEqual(
    fields.saveItems().map((i) => i.key),
    ["toggle"],
  );
  fields.edit("toggle", "enabled", false, false, async () => {});
  assert.equal(fields.saveItems().length, 0);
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

const event = (id: number, type: string, data: Record<string, unknown> = {}): DurableEvent => ({
  type,
  data,
  seq: String(id),
  gseq: String(id),
  at_ms: id,
  event_id: String(id),
  stream_id: "s",
  event_version: 1,
});

test("reducer appends to its log and indexes; a failed projection is retriable", () => {
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification(note) {
      if (note.type !== "event") return;
      if (note.event.type === "session.created") {
        Object.defineProperty(note.event.data, "features", {
          get() {
            throw new Error("invalid");
          },
        });
      }
      state = reduceState(state, { type: "event.received", event: note.event });
    },
  });
  client.handleRawMessage(
    JSON.stringify({ method: "subscription.watermark", params: { subscription_key: "k", log_epoch: "e", gseq: "0" } }),
  );
  const deliver = (params: DurableEvent) => client.handleRawMessage(JSON.stringify({ method: "event", params }));
  deliver(event(1, "input.enqueued", { message_id: "m", input_id: "i" }));
  const log = state.sessions.s.events;
  const projection = getSessionTimelineProjection(log);
  assert.throws(() => deliver(event(2, "session.created")), /invalid/);
  assert.equal(log.length, 1);
  assert.equal(client.appliedCursor?.gseq, "1");
  deliver({ ...event(2, "run.started", { input_ids: ["i"] }), run_id: "r" });
  const next = state;
  assert.equal(next.sessions.s.events, log);
  assert.equal(log.length, 2);
  assert.equal(client.appliedCursor?.gseq, "2");
  const after = getSessionTimelineProjection(log);
  assert.equal(after.runStarts, projection.runStarts);
  assert.equal(after.runStarts.get("r"), "2");
});

test("transport advances the checkpoint only after application through partial resume and live events", () => {
  const cursor = { subscription_key: "k", log_epoch: "e", gseq: "1" };
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification(note) {
      if (note.type === "event") state = reduceState(state, { type: "event.received", event: note.event });
    },
  });
  Object.assign(client.feed, {
    appliedCursor: cursor,
    activeSubscribeMode: "resume",
    subscribePhase: "resume_pending",
  });
  const deliver = (method: string, params: unknown) => {
    client.handleRawMessage(JSON.stringify({ method, params }));
    return client.appliedCursor?.gseq;
  };
  assert.equal(deliver("event", event(2, "session.created")), "1");
  assert.equal(deliver("subscription.synced", { ...cursor, gseq: "2" }), "2");
  assert.equal(deliver("event", event(3, "run.started")), "3");
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.gseq),
    ["2", "3"],
  );
});

test("durable warnings are deduplicated and bounded on replay", () => {
  const warn = (id: number, message: string) => event(id, "provider.warning", { message });
  assert.deepEqual(backendNotices([warn(1, "same"), warn(2, "same")]), ["same"]);
  assert.deepEqual(backendNotices(Array.from({ length: 10 }, (_, i) => warn(i, String(i)))), ["5", "6", "7", "8", "9"]);
});
