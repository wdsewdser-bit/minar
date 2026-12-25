import assert from "node:assert/strict";
import test from "node:test";
import { undoableRevert } from "../../src/features/revert/revertFlow.ts";
import type { DurableEvent } from "../../src/types.ts";

const ev = (type: string, operation_id?: string, data: Record<string, unknown> = {}) =>
  ({ type, operation_id, data }) as unknown as DurableEvent;
const revert = ev("context.activated", "op-a", { reason: "revert" });

test("going back can be undone while no message has been sent", () => {
  assert.equal(undoableRevert([ev("input.enqueued"), revert, ev("checkpoint.sealed", "op-a")]), true);
});
test("after a message, an undo, changed files or a new window it cannot be undone", () => {
  assert.equal(undoableRevert([revert, ev("input.enqueued")]), false);
  assert.equal(undoableRevert([revert, ev("context.activated", "undo:op-a", { reason: "revert" })]), false);
  assert.equal(undoableRevert([ev("file.change", "op-a"), revert]), false);
  assert.equal(undoableRevert([revert, ev("context.activated", "op-b", { reason: "skeletal_handoff" })]), false);
  assert.equal(undoableRevert([]), false);
});
