import assert from "node:assert/strict";
import test from "node:test";
import {
  readRunReceipt,
  receiptAvailable,
  receiptBillingProfile,
  receiptTokens,
  runElapsedMs,
} from "../src/runReceiptCore.ts";

test("run receipts must be explicitly advertised and not denied by the server", () => {
  assert.equal(receiptAvailable([], {}), false);
  assert.equal(receiptAvailable(["usage.get"], {}), false);
  assert.equal(receiptAvailable(["usage.receipt"], { "usage.receipt": true }), false);
  assert.equal(receiptAvailable(["usage.receipt"], {}), true);
});

test("the receipt lookup stays bound to the requested run, version and scope", async () => {
  const correct = { version: 1, session_id: "session", run_id: "run", scope: "main_requests_only" };
  let response: unknown = correct;
  const requests: [string, unknown][] = [];
  const client = {
    async call<T>(method: string, params = {}): Promise<T> {
      requests.push([method, params]);
      return response as T;
    },
  };
  assert.equal(await readRunReceipt(client, "session", "run"), correct);
  assert.deepEqual(requests, [["usage.receipt", { session_id: "session", run_id: "run" }]]);
  for (const changed of [{ run_id: "other" }, { session_id: "other" }, { version: 2 }, { scope: "all" }]) {
    response = { ...correct, ...changed };
    await assert.rejects(readRunReceipt(client, "session", "run"), /所属回合/);
  }
});

test("zero and missing measurements differ; route profiles never imply a debit", () => {
  assert.equal(receiptTokens(0), "0");
  assert.equal(receiptTokens(null), "未知");
  assert.equal(receiptTokens(undefined), "未知");
  assert.equal(receiptTokens(Number.NaN), "未知");
  assert.equal(receiptBillingProfile("claude_subscription"), "Claude 订阅");
  assert.equal(receiptBillingProfile("chatgpt_subscription"), "ChatGPT 订阅");
  assert.equal(receiptBillingProfile("anthropic_api"), "Anthropic API");
  assert.equal(receiptBillingProfile("unknown"), "计费口径未知");
});

test("only completed valid runtime spans produce a duration", () => {
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 100 }), 0);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 720 }), 620);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 99 }), null);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: null }), null);
});
