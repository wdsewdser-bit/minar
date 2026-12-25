import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { prefetchReasonLabel } from "../../src/features/timeline/prefetch.ts";
import { runEvent } from "../helpers/events.ts";
import { visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, openTools } = await ssrServer();

const { toolActivity } = await load("/src/features/timeline/toolCalls.ts");

const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

test("the phases of a search and its result are one card without codes", () => {
  const events = [
    runEvent(1, "prefetch.progress", {
      input_id: "i1",
      call_id: "prefetch-i1",
      phase: "local",
      state: "skipped",
      reason: "main_not_dearer",
      reason_code: "main_not_dearer",
      reason_label: "主模型不比子代理贵，预取不省钱",
      authoritative: false,
    }),
    runEvent(2, "prefetch.completed", {
      input_id: "i1",
      action: "pass",
      reason_code: "not_needed",
      reason_label: "不需要预取",
      authoritative: true,
      slices: [],
    }),
    runEvent(3, "prefetch.timing", { input_id: "i1", action: "pass", decision_api_ms: 40 }),
  ];
  assert.equal(toolActivity(events).length, 1);
  openTools(events);
  const html = renderToString(() => ToolActivity({ events }));
  const text = visibleText(html);
  assert.match(text, /预取 未注入预取证据 · 决策 40ms/);
  assert.match(text, /精确定位 未命中 子代理 因成本跳过/);
  assert.match(text, /主模型不比子代理贵/);
  assert(!html.includes("main_not_dearer"));
  assert(!/本地定位 · 完成/.test(text));
  openTools([{ data: { input_id: "i9" } }]);
  const injected = renderToString(() =>
    ToolActivity({
      events: [
        runEvent(1, "prefetch.completed", {
          input_id: "i9",
          action: "prefetch",
          slices: [{ path: "src/a.rs", start_line: 3, end_line: 9 }],
        }),
      ],
    }),
  );
  assert.match(visibleText(injected), /已注入 1 段代码/);
  assert.match(visibleText(injected), /src\/a\.rs 第 3–9 行/);
  assert.equal(prefetchReasonLabel({ reason: "rule:something new" }), "已跳过");
  assert.equal(prefetchReasonLabel({ reason_code: "unknown_price" }), "缺少价格数据");
});

test("a finished search tells exact misses, ranked hits and skipped ones apart", () => {
  const stages = { exact_slices: 0, ranked_slices: 2, subagent_cost_reason: "main_not_dearer" };
  const events = [
    runEvent(1, "prefetch.completed", {
      input_id: "i1",
      action: "prefetch",
      stages,
      slices: [
        { path: "src/a.rs", start_line: 3, end_line: 5 },
        { path: "src/b.rs", start_line: 2, end_line: 4 },
      ],
    }),
  ];
  openTools([...events, { data: { input_id: "i2" } }]);
  const text = visibleText(renderToString(() => ToolActivity({ events })));
  assert.match(text, /精确定位 未命中 排名定位 命中 2 段 子代理 因成本跳过（main_not_dearer）/);
  assert.match(text, /结论 已注入 2 段代码/);
  assert(!text.includes("不需要"));
  const negative = [
    runEvent(1, "prefetch.completed", { input_id: "i2", action: "pass", reason_code: "not_needed" }),
    runEvent(2, "prefetch.timing", { input_id: "i2", action: "pass", decision_api_ms: 40 }),
  ];
  assert.match(visibleText(renderToString(() => ToolActivity({ events: negative }))), /结论 不需要/);
});
