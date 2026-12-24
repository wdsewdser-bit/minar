import assert from "node:assert/strict";
import { test } from "node:test";
import { subagentDisplayState, subagentFailureText } from "../../src/features/subagents/subagents.ts";

// ---- 子代理 / Subagents
test("a finished subagent whose result is not delivered has a state of its own, and a failure its reason", () => {
  assert.equal(subagentDisplayState({ state: "completed", result_pending: true }), "pending_delivery");
  assert.equal(subagentDisplayState({ state: "running", result_pending: true }), "running");
  assert.equal(subagentDisplayState({ state: "completed" }), "completed");
  assert.equal(
    subagentFailureText({ state: "failed", failure_reason: "模型超时（120 s）", error: "timeout" }),
    "模型超时（120 s）",
  );
  assert.equal(subagentFailureText({ state: "failed", error: "timeout" }), "timeout");
});
