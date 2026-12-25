import assert from "node:assert/strict";
import { test } from "node:test";
import { compareRuns, inspectRun } from "../../src/features/runs/diagnostics.ts";
import { explainError } from "../../src/lib/errors.ts";
import type { ResponseSample, RunReceipt } from "../../src/rpc/wire.ts";

const sample = (at: number, batch: number | null, extras: Partial<ResponseSample> = {}): ResponseSample => ({
  key: "sample-" + at,
  at_ms: at,
  duration_ms: 10,
  timing: "stream",
  class: "read",
  batch,
  input: 10,
  read: 200,
  write: 0,
  output: 5,
  estimated_usd: 0.01,
  basis: "subscription fixture",
  ...extras,
});

function fixture(...samples: ResponseSample[]): RunReceipt {
  return {
    version: 1,
    session_id: "fixture",
    run_id: "synthetic",
    scope: "main_requests_only",
    state: "succeeded",
    started_at_ms: 100,
    ended_at_ms: 500,
    attempts: [],
    attempts_truncated: false,
    excluded_purposes: [],
    coverage: { total: 1, complete: 1, partial: 0, unknown: 0 },
    totals: { cache_read: { tokens: 800, reported_attempts: 1 } } as RunReceipt["totals"],
    diagnostics: {
      version: 1,
      truncated: false,
      rows_with_ids: 1,
      balanced_rows: 1,
      samples,
      marks: [
        { at_ms: 125, kind: "window" },
        { at_ms: 121, kind: "hint" },
        { at_ms: 499, kind: "cooldown" },
      ],
      marks_truncated: false,
    },
  };
}

test("one aggregate row can represent several observed responses; handoffs divide single-call streaks", () => {
  const inspected = inspectRun(
    fixture(sample(110, 1), sample(120, 1), sample(130, 1), sample(140, 3), sample(170, 0, { class: "no_tool" })),
  );
  assert.equal(inspected.metrics.responses, 5);
  assert.deepEqual(inspected.batch, { single: 3, multiple: 1, noTool: 1, unknown: 0, longest: 2 });
  assert.equal(inspected.metrics.model, 50);
  assert.equal(inspected.metrics.usd, 0.05);
  assert.equal(inspected.metrics.read, 800);
  assert.deepEqual(inspected.classes[0], { kind: "read", count: 4, duration: 40, cost: 0.04 });
  assert.deepEqual(
    inspected.cells[2].before.map((m) => m.kind),
    ["hint", "window"],
  );
  assert.equal(inspected.trailing[0].kind, "cooldown");
  assert.equal(inspected.metrics.cooldown, 1);
});

test("old, incomplete or truncated receipts never present missing measurements as zeros", () => {
  const receipt = fixture(sample(110, null, { class: null, duration_ms: null, estimated_usd: null }));
  const sampleOnly = inspectRun(receipt);
  assert.equal(sampleOnly.metrics.model, null);
  assert.equal(sampleOnly.metrics.single, null);
  assert.equal(sampleOnly.classes[0].kind, "unknown");
  receipt.diagnostics!.truncated = true;
  assert.equal(inspectRun(receipt).metrics.responses, null);
  receipt.diagnostics!.truncated = false;
  receipt.diagnostics!.balanced_rows = 0;
  assert.equal(inspectRun(receipt).metrics.usd, null);
  delete receipt.diagnostics;
  assert.equal(inspectRun(receipt).metrics.responses, null);
  assert.equal(inspectRun(receipt).metrics.windows, null);
});

test("compare only like-for-like price bases and time spans, preserve known zero", () => {
  const a = inspectRun(fixture(sample(110, 1)));
  const b = inspectRun(fixture(sample(110, 0, { timing: "dispatch", basis: "API", estimated_usd: 0 })));
  const row = (key: string) => compareRuns(a, b).find((r) => r.key === key)!;
  assert.equal(row("usd").b, 0);
  assert.equal(row("usd").delta, null);
  assert.equal(row("model").delta, null);
  assert.equal(row("single").delta, -1);
  assert.equal(row("read").delta, 0);
});

test("a bare error and an unavailable provider say what to check", () => {
  assert.match(
    explainError("error"),
    /The server gave no reason\. Look at the tool calls of this turn first, then check the provider\./,
  );
  assert.match(
    explainError("capability unsupported: provider:chatgpt"),
    /This model cannot be reached right now\. Check the provider again or choose another model/,
  );
});
