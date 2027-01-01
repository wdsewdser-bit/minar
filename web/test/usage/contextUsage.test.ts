import assert from "node:assert/strict";
import { test } from "node:test";
import { contextRingInfo, selectContextUsage } from "../../src/features/usage/contextUsage.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { event } from "../helpers/events.ts";

test("the restored reading wins over a replay, and later ones may be smaller", () => {
  const restored = {
    context_tokens: 112212,
    context_window: 256000,
    context_window_source: "model" as const,
    used_percent: 43.83,
    source: "reported_canonical" as const,
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  };
  const snapshot = { usage: restored, revision: "12" };
  const live = { ...restored, context_tokens: 223510, context_window_source: "global" as const, observed_at_ms: 2 };
  assert.equal(selectContextUsage(live, "11", snapshot), restored);
  assert.match(contextRingInfo(selectContextUsage(live, "11", snapshot))!.label, / \(from the settings of the model\)/);
  assert.equal(selectContextUsage({ ...live, context_tokens: 0 }, "13", snapshot), restored);
  const lower = { ...live, context_tokens: 1234 };
  assert.equal(selectContextUsage(lower, "13", snapshot), restored);
  const settled = { ...lower, settled: true };
  assert.equal(selectContextUsage(settled, "13", snapshot), settled);
  assert.equal(selectContextUsage(undefined, "13", snapshot), undefined);
  assert.equal(selectContextUsage(undefined, undefined, { usage: restored }), restored);
});

test("the ring shows no share while the size of the window is unknown", () => {
  assert.equal(
    contextRingInfo({
      context_tokens: 52000,
      context_window: null,
      used_percent: null,
      source: "reported_canonical",
      provider_id: "p",
      model_id: "m",
      observed_at_ms: 1,
    })!.percent,
    null,
  );
  const known = contextRingInfo({
    context_tokens: 126000,
    context_window: 475000,
    used_percent: 26.5,
    source: "reported_canonical",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  })!;
  assert.match(known.label, /Context window: 27% used \(73% left\), 126k of 475k tokens/);
  assert.equal(contextRingInfo(null), null);
});

test("the ring says “no data yet” before the first request and marks estimates only", () => {
  const noData = contextRingInfo({
    context_tokens: null,
    context_window: 256000,
    used_percent: null,
    source: "none",
    provider_id: "harness",
    model_id: "m",
    observed_at_ms: 0,
  })!;
  assert.equal(noData.percent, null);
  assert.equal(noData.tone, "unknown");
  assert.equal(noData.label, "Context window: no data yet, 256k tokens in all");
  assert(!noData.label.includes(" (estimated here)"));
  assert(!noData.label.includes("0%"));

  const noDataNoWin = contextRingInfo({
    context_tokens: null,
    context_window: null,
    used_percent: null,
    source: "none",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 0,
  })!;
  assert.equal(noDataNoWin.label, "Context window: no data yet");

  const agyReported = contextRingInfo({
    context_tokens: 128000,
    context_window: 512000,
    used_percent: 25,
    source: "reported_canonical",
    provider_id: "agy",
    model_id: "gemini-4-hydrogen",
    observed_at_ms: 1,
  })!;
  assert.equal(agyReported.label, "Context window: 25% used (75% left), 128k of 512k tokens");

  const estimated = contextRingInfo({
    context_tokens: 32000,
    context_window: 256000,
    used_percent: 12.5,
    source: "local_estimated",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  })!;
  assert.equal(estimated.label, "Context window: 13% used (87% left), 32k of 256k tokens (estimated here)");

  const withSrcModel = contextRingInfo({
    context_tokens: 64000,
    context_window: 128000,
    context_window_source: "model",
    used_percent: 50,
    source: "reported_canonical",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  })!;
  assert.equal(
    withSrcModel.label,
    "Context window: 50% used (50% left), 64k of 128k tokens (from the settings of the model)",
  );

  const withSrcProv = contextRingInfo({
    context_tokens: null,
    context_window: 512000,
    context_window_source: "provider",
    used_percent: null,
    source: "none",
    provider_id: "agy",
    model_id: "gemini-4-hydrogen",
    observed_at_ms: 1,
  })!;
  assert.equal(
    withSrcProv.label,
    "Context window: no data yet, 512k tokens in all (from the settings of the provider)",
  );

  const withSrcGlobal = contextRingInfo({
    context_tokens: null,
    context_window: 256000,
    context_window_source: "global",
    used_percent: null,
    source: "none",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  })!;
  assert.equal(withSrcGlobal.label, "Context window: no data yet, 256k tokens in all (from the general default)");

  const clampedClaude = contextRingInfo({
    context_tokens: 100000,
    context_window: 200000,
    context_window_source: "global",
    physical_window: 200000,
    clamped: true,
    used_percent: 50,
    source: "reported_canonical",
    provider_id: "claude-bridge",
    model_id: "claude-sonnet-5-5",
    observed_at_ms: 1,
  })!;
  assert.equal(
    clampedClaude.label,
    "Context window: 50% used (50% left), 100k of 200k tokens (from the general default) (limited to 200k by the model)",
  );
});

test("a replayed estimate never lowers a measured value", () => {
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

test("Claude reconstructed count is visibly an estimate and never labels canonical receipts", () => {
  const usage = {
    context_tokens: 1000,
    context_window: 128000,
    used_percent: (1000 / 128000) * 100,
    provider_id: "claude-bridge",
    model_id: "claude-opus-5-6",
    observed_at_ms: 1,
    text_tokenizer_source: "claude_reconstructed" as const,
  };
  const estimated = contextRingInfo({ ...usage, source: "local_estimated" })!;
  assert.match(estimated.label, /estimated here.*Claude reconstructed tokenizer/);
  const reported = contextRingInfo({ ...usage, source: "reported_canonical" })!;
  assert.doesNotMatch(reported.label, /estimated here|Claude reconstructed tokenizer/);
});
