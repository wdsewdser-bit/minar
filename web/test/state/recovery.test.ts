import assert from "node:assert/strict";
import test from "node:test";
import { classifyAwayEvent } from "../../src/app/awayNotify.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { backendNotices, createInitialState } from "../../src/state/selectors.ts";

const event = (n: number, type: string, data: Record<string, unknown>) => ({
  event_id: "recovery-" + n,
  stream_id: "s",
  gseq: String(n),
  seq: String(n),
  type,
  event_version: 1,
  at_ms: 1000 + n,
  data,
});
test("expired approval removes only its own card; restart events reset the thinking run", () => {
  let s = createInitialState();
  for (const e of [
    { ...event(1, "run.started", { run_id: "old" }), run_id: "old" },
    event(2, "permission.requested", { permission_id: "expired" }),
    event(3, "permission.requested", { permission_id: "other" }),
  ])
    s = reduceState(s, { type: "event.received", event: e });
  s = reduceState(s, { type: "permission.expired", permissionId: "expired" });
  assert.deepEqual(
    s.sessions.s.pendingPermissions.map((p) => p.permission_id),
    ["other"],
  );
  assert.equal(s.notices.at(-1), "这个审批已失效");
  for (const e of [
    event(4, "permission.resolved", { permission_id: "other", reason: "宿主重启中断，可重试" }),
    { ...event(5, "run.finished", { status: "cancelled", reason: "宿主重启中断，可重试" }), run_id: "old" },
  ])
    s = reduceState(s, { type: "event.received", event: e });
  assert.equal(s.sessions.s.activeRunId, null);
  assert.equal(s.sessions.s.pendingPermissions.length, 0);
  assert.ok(backendNotices(s.sessions.s.events).includes("宿主重启中断，可重试"));
});
test("a run cut short by a restart or a crashed session is reported, on the page and while away", () => {
  for (const reason of ["宿主重启中断，可重试", "会话意外中断，可重试"]) {
    const done = { ...event(1, "run.finished", { status: "cancelled", reason }), run_id: "r" };
    assert.deepEqual(backendNotices([done]), [reason]);
    assert.equal(classifyAwayEvent(done)?.kind, "failed", reason);
  }
  // 用户自己停的不提醒 / The user's own stop stays quiet.
  assert.equal(
    classifyAwayEvent({ ...event(2, "run.finished", { status: "cancelled", reason: "user_stop" }), run_id: "r" }),
    null,
  );
});
