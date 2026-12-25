import assert from "node:assert/strict";
import { test } from "node:test";
import { activityGroup, filterSessions } from "../../src/features/sessions/sessionFilter.ts";
import { createEmptySession } from "../../src/state/selectors.ts";

test("the search stays inside the active or the archived sessions", () => {
  const parts = {
    active: [{ ...createEmptySession("a", "调度器超时"), workspacePath: "D:/repo/alpha" }],
    archived: [{ ...createEmptySession("b", "手机配对"), archived: true }],
  };
  const found = (filter: "active" | "archived", query: string) =>
    filterSessions(parts, filter, query).map((s) => s.session_id);
  assert.deepEqual([found("active", ""), found("archived", "")], [["a"], ["b"]]);
  assert.deepEqual([found("active", " ALPHA "), found("archived", "alpha")], [["a"], []]);
  assert.deepEqual([found("active", "配对"), found("archived", "配对")], [[], ["b"]]);
});

test("a session stands under the calendar day it was last used", () => {
  const now = new Date(2026, 10, 17, 12).getTime();
  const day = 86_400_000;
  assert.equal(activityGroup(now - 3_600_000, now), "今天");
  assert.equal(activityGroup(new Date(2026, 10, 16, 23, 59).getTime(), now), "昨天");
  assert.equal(activityGroup(now - 6 * day, now), "七天内");
  assert.equal(activityGroup(now - 7 * day, now), "更早");
  assert.equal(activityGroup(undefined, now), "更早");
});
