import assert from "node:assert/strict";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import {
  contextRingInfo,
  eventsByTurn,
  inputDeliveryByMessage,
  parseContextWindowInput,
  prefetchReasonLabel,
  runIdsByUserTurn,
  selectContextUsage,
  turnFlow,
} from "../src/turnCore.ts";
import { createServer } from "./viteServer.ts";

test("replay associates injected input without duplicating the owning turn", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>) => ({
    seq: String(seq),
    gseq: String(seq),
    event_id: String(seq),
    stream_id: "s",
    type,
    event_version: 1,
    at_ms: 0,
    run_id: "run",
    data,
  });
  const first = event(1, "input.enqueued", { input_id: "a", message_id: "u1" });
  const started = event(2, "run.started", { input_ids: ["a"] });
  const queued = event(3, "input.enqueued", { input_id: "b", message_id: "u2", requested_delivery: "queue" });
  const steer = event(4, "input.enqueued", { input_id: "c", message_id: "u3", requested_delivery: "steer" });
  const delivered = event(5, "input.delivered", {
    input_id: "b",
    message_id: "u2",
    run_id: "run",
    effective_at: "next_step",
  });
  const history = [delivered, queued, first, steer, started];
  assert.deepEqual(inputDeliveryByMessage(history).get("u2"), { label: "已注入当前回合", runId: "run" });
  assert.match(inputDeliveryByMessage(history).get("u3")!.label, /打断当前输出后送达/);
  assert.deepEqual([...runIdsByUserTurn(history)], [["u1", "run"]]);
});

test("restored usage wins over replay, but later settled readings can decrease", () => {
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

import { zhOnly, zhReason } from "../src/prefs.ts";
import type { DurableEvent } from "../src/types.ts";
import { quotaWindowLabel } from "../src/usageCore.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { ToolActivity, toolActivity } = await vite.ssrLoadModule("/src/ToolActivity.tsx");
const { QuotaIndicator, QuotaDetails } = await vite.ssrLoadModule("/src/TopBar.tsx");
const { ModelChoice } = await vite.ssrLoadModule("/src/ModelChoice.tsx");
const { Thinking } = await vite.ssrLoadModule("/src/Thinking.tsx");
const visible = (html: string) =>
  html
    .replace(/<!--.*?-->/g, "")
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
const ev = (seq: number, type: string, data: Record<string, unknown>, run_id?: string) =>
  ({ seq: String(seq), gseq: String(seq), type, data, run_id }) as unknown as DurableEvent;

test("parts and tools interleave by seq; adjacent parts coalesce; one slot per call id", () => {
  const events = [
    ev(7, "message.part", { message_id: "m", kind: "reasoning", text: "先" }, "r1"),
    ev(8, "message.part", { message_id: "m", kind: "reasoning", text: "看" }, "r1"),
    ev(9, "message.part", { message_id: "m", kind: "text", text: "我来检查。" }, "r1"),
    ev(11, "tool.state", { call_id: "c1", name: "read", state: "running" }, "r1"),
    ev(12, "tool.state", { call_id: "c1", name: "read", state: "completed" }, "r1"),
    ev(15, "message.part", { message_id: "m", kind: "text", text: "结果如下。" }, "r1"),
  ];
  const flow = turnFlow([...events].reverse());
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["reasoning", "text", "tool", "text"],
  );
  assert.equal((flow[0] as { text: string }).text, "先看");
});

test("turn ownership follows run.started input ids, and a reused call id stays in its own run", () => {
  const events = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }, "r1"),
    ev(3, "input.enqueued", { message_id: "u2", input_id: "i2" }),
    ev(4, "tool.state", { call_id: "call_read_1", state: "running" }, "r1"),
    ev(5, "message.part", { message_id: "m1", kind: "text", text: "a" }, "r1"),
    ev(6, "run.started", { input_ids: ["i2"] }, "r2"),
    ev(7, "tool.state", { call_id: "call_read_1", state: "running" }, "r2"),
    ev(8, "prefetch.completed", { input_id: "i2", action: "pass" }),
  ];
  const turns = eventsByTurn(events);
  assert.deepEqual(
    turns.get("u1")!.map((e) => e.seq),
    ["4", "5"],
  );
  assert.deepEqual(
    turns.get("u2")!.map((e) => e.seq),
    ["7", "8"],
  );
});

test("prefetch phases and the authoritative outcome merge into one card without raw reason codes", () => {
  const events = [
    ev(1, "prefetch.progress", {
      input_id: "i1",
      call_id: "prefetch-i1",
      phase: "local",
      state: "skipped",
      reason: "main_not_dearer",
      reason_code: "main_not_dearer",
      reason_label: "主模型不比子代理贵，预取不省钱",
      authoritative: false,
    }),
    ev(2, "prefetch.completed", {
      input_id: "i1",
      action: "pass",
      reason_code: "not_needed",
      reason_label: "不需要预取",
      authoritative: true,
      slices: [],
    }),
    ev(3, "prefetch.timing", { input_id: "i1", action: "pass", decision_api_ms: 40 }),
  ];
  assert.equal(toolActivity(events).length, 1);
  const html = renderToString(() => ToolActivity({ events }));
  const text = visible(html);
  assert.match(text, /预取 未注入预取证据 · 决策 40ms/);
  assert.match(text, /精确定位 未命中 子代理 因成本跳过/);
  assert.match(text, /主模型不比子代理贵/);
  assert(!html.includes("main_not_dearer"));
  assert(!/本地定位 · 完成/.test(text));
  const injected = renderToString(() =>
    ToolActivity({
      events: [
        ev(1, "prefetch.completed", {
          input_id: "i9",
          action: "prefetch",
          slices: [{ path: "src/a.rs", start_line: 3, end_line: 9 }],
        }),
      ],
    }),
  );
  assert.match(visible(injected), /已注入 1 段代码/);
  assert.match(visible(injected), /src\/a\.rs 第 3–9 行/);
  assert.equal(prefetchReasonLabel({ reason: "rule:something new" }), "已跳过");
  assert.equal(prefetchReasonLabel({ reason_code: "unknown_price" }), "缺少价格数据");
});

test("prefetch completion independently describes exact misses, ranked hits and cost skips", () => {
  const stages = { exact_slices: 0, ranked_slices: 2, subagent_cost_reason: "main_not_dearer" };
  const events = [
    ev(1, "prefetch.completed", {
      input_id: "i1",
      action: "prefetch",
      stages,
      slices: [
        { path: "src/a.rs", start_line: 3, end_line: 5 },
        { path: "src/b.rs", start_line: 2, end_line: 4 },
      ],
    }),
  ];
  const text = visible(renderToString(() => ToolActivity({ events })));
  assert.match(text, /精确定位 未命中 排名定位 命中 2 段 子代理 因成本跳过（main_not_dearer）/);
  assert.match(text, /结论 已注入 2 段代码/);
  assert(!text.includes("不需要"));
  const negative = [ev(1, "prefetch.completed", { input_id: "i2", action: "pass", reason_code: "not_needed" })];
  assert.match(visible(renderToString(() => ToolActivity({ events: negative }))), /结论 不需要/);
});

test("context ring never draws a fake percentage when the window is unknown", () => {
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

test("context ring shows 暂无数据 before first request and only labels 本地估算 on fallback", () => {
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

test("parseContextWindowInput supports k suffix, blank inheritance, and range validation", () => {
  assert.deepEqual(parseContextWindowInput(""), { ok: true, value: null });
  assert.deepEqual(parseContextWindowInput("  "), { ok: true, value: null });
  assert.deepEqual(parseContextWindowInput("256k"), { ok: true, value: 256_000 });
  assert.deepEqual(parseContextWindowInput("512K"), { ok: true, value: 512_000 });
  assert.deepEqual(parseContextWindowInput("128.5k"), { ok: true, value: 128_500 });
  assert.deepEqual(parseContextWindowInput("300000"), { ok: true, value: 300_000 });
  assert.equal(parseContextWindowInput("999").ok, false);
  assert.equal(parseContextWindowInput("10000001").ok, false);
  assert.equal(parseContextWindowInput("abc").ok, false);
});

test("top bar follows the current provider: Claude bucket for Claude, cache only for custom API", () => {
  const buckets = {
    "agy:gemini": { quota_bucket_id: "agy:gemini", label: "AGY Gemini", windows: [{ id: "w", used_percent: 99 }] },
    "claude:weekly": {
      quota_bucket_id: "claude:weekly",
      label: "Claude",
      windows: [
        { id: "five_hour", used_percent: 35 },
        { id: "seven_day", used_percent: 12 },
      ],
    },
  };
  const base = { order: ["agy:gemini", "claude:weekly"], buckets, cacheMs: 1000, connection: "connected" };
  const claude = visible(
    renderToString(() =>
      QuotaIndicator({
        ...base,
        current: {
          provider_id: "claude-bridge",
          provider_class: "claude-bridge",
          quota_bucket_ids: ["claude:weekly"],
          cache_only: false,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert.match(claude, /Claude/);
  assert.match(claude, /35%/);
  assert(!claude.includes("99%"));
  const custom = visible(
    renderToString(() =>
      QuotaIndicator({
        ...base,
        current: {
          provider_id: "x",
          provider_class: "custom_api",
          quota_bucket_ids: [],
          cache_only: true,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert(!/\d+%/.test(custom));
  assert.match(custom, /缓存/);
  const details = visible(
    renderToString(() =>
      QuotaDetails({
        ...base,
        current: {
          provider_id: "x",
          provider_class: "custom_api",
          quota_bucket_ids: [],
          cache_only: true,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert.match(details, /只显示缓存状态/);
  assert.match(details, /查看全部额度/);
  assert.equal(quotaWindowLabel({ id: "five_hour" } as never), "5 小时");
  // 只有 AGY 的读数能手动刷新，别家点了也没用 / Only the AGY reading can be probed on demand.
  const withRefresh = (provider: string, bucket: string, refreshing = false) =>
    visible(
      renderToString(() =>
        QuotaDetails({
          ...base,
          refreshing,
          onRefresh() {},
          current: {
            provider_id: provider,
            provider_class: provider,
            quota_bucket_ids: [bucket],
            cache_only: false,
            selection_status: "valid",
          },
        }),
      ),
    );
  assert.match(withRefresh("agy", "agy:gemini"), /刷新额度/);
  assert.match(withRefresh("agy", "agy:gemini", true), /正在读取/);
  assert.doesNotMatch(withRefresh("claude-bridge", "claude:weekly"), /刷新额度/);
});

test("cache panel shows the observed probe, not its legacy flag", () => {
  const cacheEvents = [
    ev(1, "cache.keepalive", {
      hit: true,
      status: "succeeded",
      cache_outcome: "partial_read",
      usage: { cache_read_tokens: 100, cache_write_tokens: 99_900, cache_write_known: true },
    }),
  ];
  const props = { order: [], buckets: {}, cacheMs: 1000, connection: "connected", cacheEvents };
  const idle = visible(renderToString(() => QuotaDetails(props)));
  assert.match(idle, /读取 100，另写入 99,900 缓存 token/);
  const running = visible(renderToString(() => QuotaDetails({ ...props, turnRunning: true })));
  assert.doesNotMatch(running, /最近保活/);
});

test("model picker shows only enabled pool models and keeps the saved one marked", () => {
  const p = {
    provider_id: "x",
    kind: "chat_completions",
    base_url: "",
    api_key_env: "K",
    available: true,
    reason: "ready",
    checked_at_ms: 1,
    key_set: true,
    models_source: "api",
    models: ["a", "b", "c"],
  };
  const pool = [
    { provider_id: "x", model_id: "a", enabled: true },
    { provider_id: "x", model_id: "b", enabled: false },
  ];
  const html = visible(
    renderToString(() =>
      ModelChoice({
        target: { provider_id: "x", model_id: "c", default_thinking: "off" },
        providers: [p],
        pool,
        onChange: () => {},
        onConfigure: () => {},
        onRecheck: async () => {},
      }),
    ),
  );
  assert.match(html, / a /);
  assert(!/ b /.test(html));
  assert.match(html, /c · 当前保存值/);
});

test("thinking status: not thought renders nothing, missing text is explained, legacy fallback kept", () => {
  assert.equal(
    visible(renderToString(() => Thinking({ status: "not_thought", tokens: 0, model: "claude-haiku-5-5" }))).trim(),
    "",
  );
  assert.match(
    visible(renderToString(() => Thinking({ status: "text_unavailable", tokens: 64 }))),
    /已思考 64 tokens，供应商没有返回思考文本/,
  );
  assert.match(visible(renderToString(() => Thinking({ model: "haiku" }))), /未返回思考正文/);
});

test("Chinese-only display handles a separator right after CJK punctuation and English-only reasons", () => {
  assert.equal(
    zhOnly(
      "可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn",
    ),
    "可连通，对话权限未验证（首次真实对话后更新）",
  );
  assert.equal(
    zhReason("ChatGPT login required; no other account/provider fallback", false),
    "需要先登录，登录后重新检测",
  );
  assert.equal(zhReason("可连通", true), "可连通");
});
