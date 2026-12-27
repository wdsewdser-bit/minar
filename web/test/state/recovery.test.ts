import assert from "node:assert/strict";
import test from "node:test";
import { classifyAwayEvent } from "../../src/app/awayNotify.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { event } from "../helpers/events.ts";
import { noticesOf } from "../helpers/notices.ts";

const RESTARTED = "Interrupted by a restart of the server; it can be tried again";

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
  assert.equal(s.notices.at(-1), "This request is no longer waiting");
  for (const e of [
    event(4, "permission.resolved", { permission_id: "other", reason: RESTARTED }),
    { ...event(5, "run.finished", { status: "cancelled", reason: RESTARTED }), run_id: "old" },
  ])
    s = reduceState(s, { type: "event.received", event: e });
  assert.equal(s.sessions.s.activeRunId, null);
  assert.equal(s.sessions.s.pendingPermissions.length, 0);
  assert.ok(noticesOf(s.sessions.s.events).includes(RESTARTED));
});
test("a run cut short by a restart or a crashed session is reported, on the page and while away", () => {
  const crashed = "The session was interrupted unexpectedly; it can be tried again";
  const beforeVersion1 = ["宿主重启中断，可重试", "会话意外中断，可重试"];
  for (const reason of [RESTARTED, crashed, ...beforeVersion1]) {
    const done = { ...event(1, "run.finished", { status: "cancelled", reason }), run_id: "r" };
    assert.deepEqual(noticesOf([done]), [reason]);
    assert.equal(classifyAwayEvent(done)?.kind, "failed", reason);
  }
  // The user's own stop stays quiet.
  assert.equal(
    classifyAwayEvent({ ...event(2, "run.finished", { status: "cancelled", reason: "user_stop" }), run_id: "r" }),
    null,
  );
});
