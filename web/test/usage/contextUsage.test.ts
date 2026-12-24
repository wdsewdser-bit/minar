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
  assert.match(contextRingInfo(selectContextUsage(live, "11", snapshot))!.label, /来自：模型设置/);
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
  assert.match(known.label, /已用 27%（剩余 73%），已用 126k token，共 475k/);
  assert.equal(contextRingInfo(null), null);
});

test("the ring says 暂无数据 before the first request and marks estimates only", () => {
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
  assert.equal(noData.label, "上下文窗口：暂无数据，共 256k");
  assert(!noData.label.includes("本地估算"));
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
  assert.equal(noDataNoWin.label, "上下文窗口：暂无数据");

  const agyReported = contextRingInfo({
    context_tokens: 128000,
    context_window: 512000,
    used_percent: 25,
    source: "reported_canonical",
    provider_id: "agy",
    model_id: "gemini-4-hydrogen",
    observed_at_ms: 1,
  })!;
  assert.equal(agyReported.label, "上下文窗口：已用 25%（剩余 75%），已用 128k token，共 512k");

  const estimated = contextRingInfo({
    context_tokens: 32000,
    context_window: 256000,
    used_percent: 12.5,
    source: "local_estimated",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 1,
  })!;
  assert.equal(estimated.label, "上下文窗口：已用 13%（剩余 87%），已用 32k token，共 256k（本地估算）");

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
  assert.equal(withSrcModel.label, "上下文窗口：已用 50%（剩余 50%），已用 64k token，共 128k（来自：模型设置）");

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
  assert.equal(withSrcProv.label, "上下文窗口：暂无数据，共 512k（来自：供应商设置）");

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
  assert.equal(withSrcGlobal.label, "上下文窗口：暂无数据，共 256k（来自：全局默认）");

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
    "上下文窗口：已用 50%（剩余 50%），已用 100k token，共 200k（来自：全局默认）（受模型上限 200k 限制）",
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
