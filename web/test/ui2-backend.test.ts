import assert from "node:assert/strict";
import test from "node:test";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState, currentQuotaBuckets } from "../src/state/selectors.ts";
import type { DurableEvent, UsageResult } from "../src/types.ts";

const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
  event_id: String(seq),
  gseq: String(seq),
  seq: String(seq),
  stream_id: "s",
  type,
  at_ms: seq,
  data,
});
test("message thinking provenance, attachments and context are data-layer state", () => {
  let state = createInitialState();
  for (const e of [
    event(1, "input.enqueued", { message_id: "u", text: "user original", attachments: [{ id: "a", name: "x.txt" }] }),
    event(2, "message.finalized", {
      message_id: "m",
      role: "assistant",
      text: "answer",
      raw_thinking_tokens: 0,
      thinking_status: "not_thought",
      order_source: "durable_parts",
      parts: [],
    }),
    event(3, "context.usage", {
      context_tokens: 25,
      context_window: 100,
      used_percent: 25,
      source: "reported_canonical",
      provider_id: "p",
      model_id: "m",
      observed_at_ms: 3,
    }),
  ])
    state = reduceState(state, { type: "event.received", event: e });
  assert.equal(state.sessions.s.messages.find((m) => m.message_id === "m")?.thinkingStatus, "not_thought");
  assert.equal(state.sessions.s.messages.find((m) => m.message_id === "u")?.attachments?.[0].name, "x.txt");
  assert.equal(state.sessions.s.contextUsage?.used_percent, 25);
});
test("replaying provisional context usage never lowers a measured reading", () => {
  const usage = {
    context_tokens: 250,
    context_window: 1000,
    used_percent: 25,
    source: "reported_canonical",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  };
  let state = createInitialState();
  const apply = (seq: number, type: string, data: Record<string, unknown>) => {
    state = reduceState(state, { type: "event.received", event: event(seq, type, data) });
  };
  apply(1, "context.usage", usage);
  apply(2, "context.usage", { ...usage, context_tokens: 0 });
  apply(3, "context.usage", { ...usage, context_tokens: 10 });
  apply(4, "context.usage", { ...usage, context_tokens: 50, source: "local_estimated" });
  assert.equal(state.sessions.s.contextUsage?.context_tokens, 250);
  assert.equal(state.sessions.s.contextUsageSeq, "1");
  apply(5, "context.usage", { ...usage, context_tokens: 10, settled: true });
  assert.equal(state.sessions.s.contextUsage?.context_tokens, 10);
  apply(6, "context.activated", { reason: "skeletal_handoff" });
  assert.equal(state.sessions.s.contextUsage, undefined);
  assert.equal(state.sessions.s.contextUsageSeq, "6");
});
test("current provider quota never defaults to AGY for other providers", () => {
  const usage = {
    quota_buckets: [
      { quota_bucket_id: "agy:gemini", provider_id: "agy", label: "AGY", windows: [] },
      { quota_bucket_id: "claude:weekly", provider_id: "claude-bridge", label: "Claude", windows: [] },
    ],
    current_provider: {
      provider_id: "claude-bridge",
      provider_class: "claude-bridge",
      quota_bucket_ids: ["claude:weekly"],
      cache_only: false,
      selection_status: "valid",
    },
    cache_ttl_remaining_ms: null,
  } as UsageResult;
  assert.deepEqual(
    currentQuotaBuckets(usage).map((b) => b.quota_bucket_id),
    ["claude:weekly"],
  );
  usage.current_provider = {
    provider_id: "api",
    provider_class: "custom_api",
    quota_bucket_ids: [],
    cache_only: true,
    selection_status: "valid",
  };
  assert.deepEqual(currentQuotaBuckets(usage), []);
});
