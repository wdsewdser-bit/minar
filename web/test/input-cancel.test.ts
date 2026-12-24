import assert from "node:assert/strict";
import { test } from "node:test";
import { canWithdrawInput, withdrawInput } from "../src/inputCancelCore.ts";
import { type HarnessRpcClient, RpcError } from "../src/rpcCore.ts";
import { getSessionTimelineProjection } from "../src/turnCore.ts";
import type { DurableEvent } from "../src/types.ts";

const methods = ["initialize", "turn.send", "input.cancel"];
test("queue cancellation shows only with explicit support and send permission", () => {
  assert.equal(canWithdrawInput(methods, {}, ["send"]), true);
  assert.equal(canWithdrawInput(methods, {}, ["read"]), false);
  assert.equal(canWithdrawInput(methods.slice(0, 2), {}, ["send"]), false);
  assert.equal(canWithdrawInput(methods, { "input.cancel": true }, ["send"]), false);
});

test("a cancel is bound to the specific input: not-pending and no confirmation differ from a success", async () => {
  const client = (value: unknown, error?: unknown) =>
    ({
      mutate: async (method, params) => {
        assert.equal(method, "input.cancel");
        assert.deepEqual(params, { session_id: "s", input_id: "i" });
        if (error) throw error;
        return value;
      },
    }) as Pick<HarnessRpcClient, "mutate">;
  assert.equal(await withdrawInput(client({ status: "cancelled", input_id: "i" }), "s", "i"), "cancelled");
  assert.equal(await withdrawInput(client({ status: "cancelled", input_id: "other" }), "s", "i"), "unconfirmed");
  assert.equal(await withdrawInput(client(null, new Error("disconnected")), "s", "i"), "unconfirmed");
  assert.equal(
    await withdrawInput(client(null, new RpcError(-32019, "INPUT_NOT_PENDING", "input.cancel")), "s", "i"),
    "not_pending",
  );
});

function event(n: number, type: string, data: Record<string, unknown>): DurableEvent {
  return { at_ms: n, seq: String(n), gseq: String(n), type, event_version: 1, stream_id: "s", event_id: "e" + n, data };
}

test("only certified pending user text is cancelable, until its claim/start or terminal", () => {
  const queue = event(1, "input.enqueued", {
    input_id: "i",
    message_id: "m",
    requested_delivery: "queue",
    cancelable_before_dispatch: true,
  });
  const other = event(2, "input.enqueued", {
    input_id: "i2",
    message_id: "m2",
    requested_delivery: "queue",
    cancelable_before_dispatch: true,
  });
  const legacy = event(3, "input.enqueued", { input_id: "old", message_id: "legacy", requested_delivery: "queue" });
  const steer = event(4, "input.enqueued", { input_id: "steer", message_id: "insert", requested_delivery: "steer" });
  const notification = event(5, "input.enqueued", {
    input_id: "notice",
    message_id: "sys",
    role: "system_notification",
    requested_delivery: "queue",
  });
  const events = [queue, other, legacy, steer, notification];
  const delivery = (list: DurableEvent[]) => getSessionTimelineProjection(list).inputDelivery;
  assert.equal(delivery(events).get("m")?.cancelInputId, "i");
  for (const id of ["legacy", "insert", "sys"]) assert.equal(delivery(events).get(id)?.cancelInputId, undefined);
  const dispatch = event(6, "input.dispatching", { input_id: "i", message_id: "m" });
  assert.deepEqual(delivery([...events, dispatch]).get("m"), { label: "正在投递 · 不可撤回" });
  const start = event(7, "run.started", { input_ids: ["i"], run_id: "run" });
  assert.equal(delivery([...events, start]).get("m"), undefined);
  const cancelled = event(8, "input.cancelled", {
    input_id: "i",
    message_id: "m",
    reason: "user_cancelled_before_delivery",
  });
  const projected = delivery([...events, cancelled]);
  assert.deepEqual(projected.get("m"), { label: "已撤回 · 未投递" });
  assert.equal(projected.get("m2")?.cancelInputId, "i2");
});
