import assert from "node:assert/strict";
import test from "node:test";
import { undoableRevert } from "../../src/features/revert/revertFlow.ts";
import type { DurableEvent } from "../../src/types.ts";

const ev = (type: string, operation_id?: string, data: Record<string, unknown> = {}) =>
  ({ type, operation_id, data }) as unknown as DurableEvent;
const revert = ev("context.activated", "op-a", { reason: "revert" });

test("未发消息的上下文回退可撤销 / an unsent context revert is undoable", () => {
  assert.equal(undoableRevert([ev("input.enqueued"), revert, ev("checkpoint.sealed", "op-a")]), true);
});
test("发消息、撤销过、动过文件或换窗后不可撤销 / not undoable afterwards", () => {
  assert.equal(undoableRevert([revert, ev("input.enqueued")]), false);
  assert.equal(undoableRevert([revert, ev("context.activated", "undo:op-a", { reason: "revert" })]), false);
  assert.equal(undoableRevert([ev("file.change", "op-a"), revert]), false);
  assert.equal(undoableRevert([revert, ev("context.activated", "op-b", { reason: "skeletal_handoff" })]), false);
  assert.equal(undoableRevert([]), false);
});
