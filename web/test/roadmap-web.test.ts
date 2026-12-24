import assert from "node:assert/strict";
import test from "node:test";
import { explainError } from "../src/lib/errors.ts";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState, NOTICE_LIMIT } from "../src/state/selectors.ts";

test("all transient notice paths deduplicate and retain only the latest distinct banners", () => {
  let s = createInitialState();
  for (let i = 0; i < NOTICE_LIMIT * 2; i++) s = reduceState(s, { type: "notice.push", message: String(i) });
  for (let i = 0; i < 2; i++) {
    s = reduceState(s, { type: "permission.expired", permissionId: "expired" });
    s = reduceState(s, { type: "capability.unsupported", method: "unknown", message: "不可用" });
  }
  assert.equal(s.notices.length, NOTICE_LIMIT);
  assert.deepEqual(s.notices.slice(-2), ["这个审批已失效", "不可用"]);
  assert.ok(!s.notices.includes("0"));
});

import { FirstSession } from "../src/features/composer/firstSession.ts";
import type { HarnessRpcClient } from "../src/rpc/client.ts";
import { RpcUnconfirmedError } from "../src/rpc/codec.ts";

test("losing the first create ACK retries only the same device, workspace, command and original body", async () => {
  const sent: { method: string; params: unknown; id: string }[] = [];
  const first = new FirstSession();
  let fail = true;
  const client = {
    mutate: async (method: string, params: unknown, { commandId: id }: { commandId: string }) => {
      sent.push({ method, params, id });
      if (fail) throw new RpcUnconfirmedError(method, "lost");
      return { session_id: "new", seq: "1" };
    },
  } as unknown as HarnessRpcClient;
  const p = {
    workspace_id: "a",
    title: "first",
    baseline_tier: "med",
    inherit_auto_selection: true,
    policy_id: "default",
  } as const;
  await assert.rejects(first.create(client, "d", p), /lost/);
  await assert.rejects(first.create(client, "d", { ...p, workspace_id: "b" }), /工作目录/);
  fail = false;
  assert.deepEqual(await first.create(client, "d", { ...p, title: "changed", baseline_tier: "low" }), {
    sessionId: "new",
    seq: "1",
    title: "first",
  });
  assert.equal(sent.length, 2);
  assert.equal(sent[0].method, "session.create");
  assert.deepEqual(sent[0], sent[1]);
  fail = true;
  await assert.rejects(first.create(client, "d", p), /lost/);
  await assert.rejects(first.create(client, "other", p), /lost/);
  assert.notEqual(sent[1].id, sent[2].id);
  assert.notEqual(sent[2].id, sent[3].id);
});
test("an unassigned draft survives directory and baseline refreshes until explicit selection", () => {
  let s = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [{ session_id: "other" }],
    keepHome: true,
  });
  assert.equal(s.activeSessionId, null);
  s = reduceState(s, {
    type: "baseline.commit",
    baseline: { subscriptionKey: "k", cutGseq: "4", timeline: [], liveBlocks: [] },
    logEpoch: "x",
    keepHome: true,
  });
  assert.equal(s.activeSessionId, null);
  const event = {
    stream_id: "other",
    seq: "2",
    gseq: "5",
    type: "session.created",
    data: { title: "other" },
  } as DurableEvent;
  s = reduceState(s, { type: "event.received", event, keepHome: true });
  assert.equal(s.activeSessionId, null);
  assert.equal(s.sessions.other.title, "other");
  s = reduceState(s, { type: "session.select", sessionId: "new" });
  assert.equal(s.activeSessionId, "new");
});
test("bare error and provider unavailable explain what to verify instead of a generic error label", () => {
  assert.match(explainError("error"), /未提供具体原因/);
  assert.match(explainError("capability unsupported: provider:chatgpt"), /模型通道/);
});

import { getSessionTimelineProjection } from "../src/features/timeline/projection.ts";
import { windowLabel } from "../src/features/usage/contextUsage.ts";
import type { DurableEvent } from "../src/types.ts";

test("window number counts only skeletal handoffs and never borrows a reason from a different epoch", () => {
  const ev = (seq: number, type: string, data: Record<string, unknown> = {}) =>
    ({ type, seq: String(seq), data }) as DurableEvent;
  const start = ev(1, "session.created");
  const handoff = ev(2, "context.activated", { reason: "skeletal_handoff", epoch_id: "a" });
  const same = ev(3, "context.bridge_handoff", { reason: "force", epoch_id: "a", input_tokens: 498000 });
  const revert = ev(4, "context.activated", { reason: "revert" });
  const next = ev(5, "context.activated", { reason: "skeletal_handoff", epoch_id: "b" });
  const late = ev(6, "context.bridge_handoff", { reason: "requested", epoch_id: "a" });
  const get = (events: DurableEvent[]) => windowLabel(getSessionTimelineProjection(events).window);
  assert.equal(get([start]), "第 1 窗");
  assert.match(get([handoff, same]), /至少第 2 窗/);
  assert.match(get([start, handoff, same, revert]), /第 2 窗.*自动换窗.*498k/);
  assert.match(get([start, handoff, same, revert, next, late]), /第 3 窗.*未记录/);
  assert.match(
    get([
      start,
      handoff,
      same,
      revert,
      next,
      late,
      ev(7, "context.bridge_handoff", { reason: "requested", epoch_id: "b" }),
    ]),
    /第 3 窗.*主动换窗/,
  );
});
