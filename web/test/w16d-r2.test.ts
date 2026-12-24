import assert from "node:assert/strict";
import test from "node:test";
import { AuthGeneration, requireCookie } from "../src/features/auth/authGeneration.ts";
import { explainError } from "../src/lib/errors.ts";
import { pairConsume } from "../src/rpc/auth.ts";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState } from "../src/state/selectors.ts";

const event = (n: number, type: string, data: Record<string, unknown>) => ({
  event_id: "r2-e" + n,
  stream_id: "s",
  gseq: String(n),
  seq: String(n),
  type,
  event_version: 1,
  at_ms: 1000 + n,
  data,
});
test("r2 accepted and finalized user message share one card live and on baseline replay", () => {
  const timeline = [
    event(1, "input.enqueued", { message_id: "u", text: "hello" }),
    event(2, "message.finalized", { message_id: "u", role: "user", text: "hello" }),
  ];
  let state = createInitialState();
  for (const e of timeline) state = reduceState(state, { type: "event.received", event: e });
  assert.equal(state.sessions.s.messages.length, 1);
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: { timeline, liveBlocks: [], subscriptionKey: "x", cutGseq: "2" } as any,
  });
  assert.equal(state.sessions.s.messages.length, 1);
});
test("r2 file restore denials explain the exec permission, provider denials do not", () => {
  assert.match(explainError("session.revert: FORBIDDEN"), /exec/);
  assert.ok(!explainError("provider.save: FORBIDDEN").includes("文件恢复"));
  assert.ok(!explainError("FORBIDDEN").includes("供应商状态"));
});
test("r2 a baseline does not take the selection away from a new session", () => {
  let s = createInitialState();
  s = reduceState(s, { type: "session.select", sessionId: "new-session" });
  s = reduceState(s, {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: {
      timeline: [{ ...event(1, "session.created", { title: "old" }), stream_id: "old" }],
      liveBlocks: [],
      subscriptionKey: "x",
      cutGseq: "1",
    } as any,
  });
  assert.equal(s.activeSessionId, "new-session");
});
test("r2 permission path preview and resolution remain visible and distinct between retry requests", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "event.received",
    event: event(1, "permission.requested", {
      permission_id: "first",
      action: "write",
      resources: ["a.txt"],
      preview: "hello",
    }),
  });
  assert.equal(s.sessions.s.pendingPermissions[0].preview, "hello");
  assert.deepEqual(s.sessions.s.pendingPermissions[0].resources, ["a.txt"]);
  s = reduceState(s, { type: "event.received", event: event(2, "permission.resolved", { permission_id: "first" }) });
  assert.equal(s.sessions.s.pendingPermissions.length, 0);
  s = reduceState(s, {
    type: "event.received",
    event: event(3, "permission.requested", { permission_id: "second", action: "write", resources: ["a.txt"] }),
  });
  assert.equal(s.sessions.s.pendingPermissions[0].permission_id, "second");
});
test("r2 stale cookie probe cannot erase a successful pairing and missing cookie never silently succeeds", () => {
  const auth = new AuthGeneration();
  const probe = auth.current();
  const attempt = auth.begin();
  assert.equal(auth.isCurrent(probe), false);
  assert.equal(auth.isCurrent(attempt), true);
  const duringPair = auth.current();
  auth.begin();
  assert.equal(auth.isCurrent(duringPair), false);
  assert.throws(() => requireCookie(null), /Cookie/);
  assert.deepEqual(requireCookie({ device_id: "d" }), { device_id: "d" });
});
test("r2 invalid first pair code produces an actionable visible error and second code can succeed", async () => {
  const original = globalThis.fetch;
  try {
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ error: { message: "UNAUTHENTICATED" } }), { status: 401 });
    await assert.rejects(pairConsume("01234567"), /配对码无效、已使用或已过期/);
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ device_id: "paired", scopes: ["read"] }), { status: 200 });
    assert.equal((await pairConsume("ABCDEFGH")).device_id, "paired");
  } finally {
    globalThis.fetch = original;
  }
});
test("r2 first user message never derives a title locally; server session.changed is authoritative", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "event.received",
    event: event(1, "session.created", { title: "会话 / Session 1", baseline_tier: "med" }),
  });
  s = reduceState(s, {
    type: "event.received",
    event: event(2, "input.enqueued", { message_id: "u", text: "自动标题来自这里" }),
  });
  assert.equal(s.sessions.s.title, "会话 / Session 1");
  assert.equal(s.sessions.s.lastActivityAtMs, 1002);
  s = reduceState(s, {
    type: "event.received",
    event: event(3, "session.changed", { patch: { title: "自动标题来自这里", baseline_tier: "low" } }),
  });
  assert.equal(s.sessions.s.title, "自动标题来自这里");
  assert.equal(s.sessions.s.activeTier, "low");
  assert.equal(Object.keys(s.sessions).length, 1);
});
test("r2 a cancelled run clears the active run", () => {
  let s = createInitialState();
  s = reduceState(s, { type: "event.received", event: { ...event(1, "run.started", { run_id: "r" }), run_id: "r" } });
  assert.equal(s.sessions.s.activeRunId, "r");
  s = reduceState(s, {
    type: "event.received",
    event: { ...event(2, "run.finished", { run_id: "r", status: "cancelled" }), run_id: "r" },
  });
  assert.equal(s.sessions.s.activeRunId, null);
});
