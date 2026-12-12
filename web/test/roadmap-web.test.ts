import test from "node:test";
import assert from "node:assert/strict";
import { createInitialState, NOTICE_LIMIT, reduceState } from "../src/stateCore.ts";

test("all transient notice paths deduplicate and retain only the latest distinct banners", () => {
  let s = createInitialState();
  for (let i = 0; i < NOTICE_LIMIT * 2; i++) s = reduceState(s, {type: "notice.push", message: String(i)});
  for (let i = 0; i < 2; i++) {
    s = reduceState(s, {type: "permission.expired", permissionId: "expired"});
    s = reduceState(s, {type: "capability.unsupported", method: "unknown", message: "不可用"});
  }
  assert.equal(s.notices.length, NOTICE_LIMIT);
  assert.deepEqual(s.notices.slice(-2), ["这个审批已失效", "不可用"]);
  assert.ok(!s.notices.includes("0"));
});
