import assert from "node:assert/strict";
import test from "node:test";
import { readRunReceipt, receiptBillingProfile, receiptTokens, runElapsedMs } from "../../src/features/runs/receipt.ts";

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
    await assert.rejects(
      readRunReceipt(client, "session", "run"),
      /The usage details have another version or belong to another turn/,
    );
  }
});

test("zero and missing measurements differ; route profiles never imply a debit", () => {
  assert.equal(receiptTokens(0), "0");
  assert.equal(receiptTokens(null), "Unknown");
  assert.equal(receiptTokens(undefined), "Unknown");
  assert.equal(receiptTokens(Number.NaN), "Unknown");
  assert.equal(receiptBillingProfile("claude_subscription"), "Claude subscription");
  assert.equal(receiptBillingProfile("chatgpt_subscription"), "ChatGPT subscription");
  assert.equal(receiptBillingProfile("anthropic_api"), "Anthropic API");
  assert.equal(receiptBillingProfile("unknown"), "Billing unknown");
});

test("only completed valid runtime spans produce a duration", () => {
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 100 }), 0);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 720 }), 620);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: 99 }), null);
  assert.equal(runElapsedMs({ started_at_ms: 100, ended_at_ms: null }), null);
});
