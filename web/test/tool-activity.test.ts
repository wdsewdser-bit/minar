import assert from "node:assert/strict";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { toolEventsForMessage } from "../src/toolTimeline.ts";
import type { DurableEvent } from "../src/types.ts";
import { createServer } from "./viteServer.ts";

/** 去掉标签后的可见文本，断言不依赖具体 DOM 结构 / Visible text without tags. */
const text = (html: string) =>
  html
    .replace(/<!--.*?-->/g, "")
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { ToolActivity, toolActivity } = await vite.ssrLoadModule("/src/ToolActivity.tsx");
test("native bridge tool lifecycle produces one safe card with output, also on replay", () => {
  const events = [
    { type: "tool.state", data: { call_id: "native-1", name: "bash", state: "running", rationale: "中文命令" } },
    {
      type: "tool.state",
      data: { call_id: "native-1", name: "bash", state: "completed", output: "中文输出<script>bad</script>" },
    },
  ];
  assert.equal(toolActivity(events).length, 1);
  const html = renderToString(() => ToolActivity({ events }));
  assert.match(html, /bash/);
  assert.match(html, /中文输出/);
  assert.match(html, /完成/);
  assert(!html.includes("<script>"));
  assert.match(html, /中文命令/);
});
test("subagent card renders tier, model, automatic tag and separated trigger vs failure reason", () => {
  const events = [
    {
      type: "tool.state",
      data: {
        call_id: "sub-1",
        name: "subagent",
        state: "running",
        tier: "med",
        automatic: true,
        trigger_reason: "连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT",
        brief: "Original user request: fix build",
      },
    },
    {
      type: "subagent.started",
      data: { call_id: "sub-1", tier: "med", provider: "claude-bridge", model: "claude-sonnet-5-5", automatic: true },
    },
    {
      type: "subagent.failed",
      data: {
        call_id: "sub-1",
        tier: "med",
        provider: "claude-bridge",
        model: "claude-sonnet-5-5",
        automatic: true,
        duration_ms: 42,
        error: "reasoning_extraction",
      },
    },
    {
      type: "tool.state",
      data: {
        call_id: "sub-1",
        name: "subagent",
        state: "failed",
        tier: "med",
        provider: "claude-bridge",
        model: "claude-sonnet-5-5",
        automatic: true,
        duration_ms: 42,
        output: "子代理失败，主会话保持原模型继续；原因：reasoning_extraction",
      },
    },
  ];
  const items = toolActivity(events);
  assert.equal(items.length, 1);
  assert.equal(items[0].model, "claude-sonnet-5-5");
  const html = renderToString(() => ToolActivity({ events }));
  assert.match(html, /subagent-card/);
  assert.match(html, /claude-sonnet-5-5/);
  assert.match(html, /防滑坡/);
  assert.match(html, /触发原因/);
  assert.match(html, /失败原因/);
  assert(!/<details[^>]*\sopen/.test(html), "subagent card is collapsed to one line by default");
  assert.match(text(html), /派发 med · claude-sonnet-5-5 · 防滑坡 失败/);
  assert.match(html, /class="st st-failed has-rest">失败<\/span>/);
  assert.match(html, /reasoning_extraction/);
  assert.match(html, /42 ms/);
});
test("subagent.completed event updates card state and separates trigger from conclusion", () => {
  const events = [
    {
      type: "tool.state",
      data: {
        call_id: "sub-2",
        name: "subagent",
        state: "running",
        tier: "med",
        automatic: true,
        trigger_reason: "连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT",
        brief: "Consecutive failed tool operations: BASH_NON_ZERO_EXIT",
      },
    },
    {
      type: "subagent.started",
      data: { call_id: "sub-2", tier: "med", provider: "claude-bridge", model: "claude-sonnet-5-5", automatic: true },
    },
    {
      type: "subagent.completed",
      data: {
        call_id: "sub-2",
        tier: "med",
        provider: "claude-bridge",
        model: "claude-sonnet-5-5",
        automatic: true,
        duration_ms: 1234,
        summary: "Use python3 instead of node.",
        usage: { input_tokens: 500, output_tokens: 60 },
      },
    },
  ];
  const items = toolActivity(events);
  assert.equal(items.length, 1);
  assert.equal(items[0].state, "completed");
  const html = renderToString(() => ToolActivity({ events }));
  assert.match(text(html), /派发 med · claude-sonnet-5-5 · 防滑坡 完成/);
  assert.match(html, /class="st st-completed has-rest">完成<\/span>/);
  assert.match(html, /触发原因/);
  assert.match(html, /连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT/);
  assert.match(html, /子代理结论/);
  assert.match(html, /Use python3 instead of node./);
  assert.match(html, /1234 ms/);
  assert.match(html, /输入 500 · 输出 60/);
  const triggerIdx = html.indexOf("subagent-trigger");
  const conclusionIdx = html.indexOf("subagent-conclusion");
  assert.ok(triggerIdx >= 0 && conclusionIdx > triggerIdx);
});
test("pass decisions have one quiet collapsed replayable timeline entry", () => {
  const event = { type: "prefetch.timing", data: { input_id: "i1", action: "pass", decision_api_ms: 321 } };
  assert.equal(toolActivity([event, event]).length, 1);
  const html = renderToString(() => ToolActivity({ events: [event] }));
  assert.match(text(html), /预取 不需要 · 决策 321ms/);
  assert.match(html, /prefetch-pass/);
  assert(!html.includes(" open"));
  assert(!html.includes("跳过调查"));
  assert.equal(toolActivity([{ ...event, data: { ...event.data, action: "prefetch" } }]).length, 0);
});
test("prefetch uses its own trigger label", () => {
  const html = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "subagent.started",
          data: { call_id: "prefetch", automatic: true, trigger: "prefetch", trigger_reason: "decision API" },
        },
      ],
    }),
  );
  assert.match(html, /预取调查/);
  assert(!html.includes("防滑坡"));
});
test("prefetch local/agent progress is replayable, timed and only active agents are skippable", () => {
  const e = (data: Record<string, unknown>) => ({ type: "prefetch.progress", data: { call_id: "p", ...data } });
  const local = renderToString(() =>
    ToolActivity({ events: [e({ phase: "local", state: "completed", duration_ms: 12 })] }),
  );
  assert.match(local, /精确定位/);
  assert.match(local, /12 ms/);
  assert(!local.includes("跳过调查"));
  const agent = renderToString(() =>
    ToolActivity({
      events: [e({ phase: "agent", state: "running", skippable: true, duration_ms: 18 })],
      onSkipPrefetch: async () => {},
    }),
  );
  assert.match(agent, /子代理调查/);
  assert.match(agent, /跳过调查，继续本轮/);
  const done = [
    e({ phase: "agent", state: "running", skippable: true }),
    e({ phase: "agent", state: "skipped", skippable: false, duration_ms: 25 }),
  ];
  assert.equal(toolActivity(done).length, 1);
  const html = renderToString(() => ToolActivity({ events: done, onSkipPrefetch: async () => {} }));
  assert.match(html, /25 ms/);
  assert(!html.includes("跳过调查"));
});
test("grep preview is the actual output prefix, not a relevance-selected source row", () => {
  const output = JSON.stringify({
    matches: [
      {
        path: "src/scheduler.rs",
        line: 480,
        text: "settle_timeout_window",
        after: [{ line: 481, text: "helper_481" }],
      },
    ],
  });
  const html = renderToString(() =>
    ToolActivity({
      events: [{ type: "tool.state", data: { call_id: "g", name: "grep", state: "completed", output } }],
    }),
  );
  assert.match(html, /settle_timeout_window/);
  assert.match(html, /helper_481/);
  assert(html.indexOf("settle_timeout_window") < html.indexOf("helper_481"));
});

test("tool card prefers server display for read/bash/grep and falls back when absent", () => {
  const readRaw = JSON.stringify({
    blake3: "deadbeef",
    numbered_content: "1: a\r\n2: b",
    path: "src/a.rs",
    start_line: 1,
    end_line: 2,
  });
  const readWithDisplay = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "tool.state",
          data: {
            call_id: "r1",
            name: "read",
            state: "completed",
            output: '{"blake3":"raw"}',
            display: { summary: "src/a.rs · 第 1–2 行", body: "1: from_server\n2: ok", kind: "rust" },
          },
        },
      ],
    }),
  );
  assert.match(readWithDisplay, /data-tool-kind="rust"/);
  assert.match(readWithDisplay, /1: from_server/);
  assert(!readWithDisplay.includes("blake3"));

  const readFallback = renderToString(() =>
    ToolActivity({
      events: [{ type: "tool.state", data: { call_id: "r2", name: "read", state: "completed", output: readRaw } }],
    }),
  );
  assert.match(readFallback, /src\/a\.rs · 第 1–2 行/);
  assert.match(readFallback, /1: a/);
  assert(!readFallback.includes("deadbeef"));

  const bashWithDisplay = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "tool.state",
          data: {
            call_id: "b1",
            name: "bash",
            state: "completed",
            output: '{"job_id":"j1"}',
            display: { summary: "退出码 0", body: "ok_line", kind: "bash" },
          },
        },
      ],
    }),
  );
  assert.match(bashWithDisplay, /data-tool-kind="bash"/);
  assert.match(bashWithDisplay, /退出码 0/);
  assert.match(bashWithDisplay, /ok_line/);
  assert(!bashWithDisplay.includes("job_id"));

  const grepWithDisplay = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "tool.state",
          data: {
            call_id: "g1",
            name: "grep",
            state: "completed",
            output: '{"rev_short":"9a68979c"}',
            display: { summary: "命中 1 处", body: "src/a.rs:10\n> 10: fn main()", kind: "grep" },
          },
        },
      ],
    }),
  );
  assert.match(grepWithDisplay, /data-tool-kind="grep"/);
  assert.match(grepWithDisplay, /命中 1 处/);
  assert.match(grepWithDisplay, /10: fn main\(\)/);
  assert(!grepWithDisplay.includes("9a68979c"));
});
test("no-tool pass turn survives message filtering and renders on live and reverse replay", () => {
  const e = (seq: number, type: string, data: Record<string, unknown>) =>
    ({ seq: String(seq), type, data }) as DurableEvent;
  const events = [
    e(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    e(2, "run.started", {}),
    e(3, "input.enqueued", { message_id: "u2", input_id: "i2" }),
    e(4, "prefetch.timing", { input_id: "i1", action: "pass", decision_api_ms: 630 }),
    e(5, "message.created", { role: "assistant", text: "一句回答" }),
  ];
  for (const source of [events, [...events].reverse()]) {
    const filtered = toolEventsForMessage(source, "u1");
    assert.equal(filtered.length, 1);
    assert.match(text(renderToString(() => ToolActivity({ events: filtered }))), /预取 不需要 · 决策 630ms/);
    assert.equal(toolEventsForMessage(source, "u2").length, 0);
  }
});

test("automatic tier renders without tools and explicit choice stays quiet", () => {
  const event = {
    seq: "2",
    type: "tier.decision",
    data: {
      input_id: "i",
      message_id: "u",
      selected: "med",
      adopted: true,
      reason: "upgrade",
      advice: { reason: "实现、调试或分析" },
    },
  } as DurableEvent;
  const events = toolEventsForMessage([event], "u");
  assert.match(
    renderToString(() => ToolActivity({ events })),
    /自动 · med（实现、调试或分析）/,
  );
  assert.equal(toolEventsForMessage([event], "other").length, 0);
  assert(
    !renderToString(() =>
      ToolActivity({ events: [{ ...event, data: { ...event.data, reason: "explicit_selection" } }] }),
    ).includes("自动 ·"),
  );
});

test("effort mode renders actual thinking with reason and not a model tier", () => {
  const event = {
    type: "tier.decision",
    data: {
      selected: "med",
      selected_effort: "high",
      adopted: true,
      reason: "upgrade",
      advice: { mode: "effort", reason: "深入分析" },
    },
  };
  assert.match(
    renderToString(() => ToolActivity({ events: [event] })),
    /自动 · 思考 high（深入分析）/,
  );
});
test("prefetch card displays Chinese labels for rule(a), rule(b) and net-negative auto-off", () => {
  const ruleB = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "prefetch.completed",
          data: {
            input_id: "i-b",
            action: "skipped",
            reason_code: "no_source_workset",
            reason_label: "没有可定位的源码文件",
          },
        },
      ],
    }),
  );
  assert.match(text(ruleB), /预取 没有可定位的源码文件/);

  const ruleA = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "prefetch.completed",
          data: {
            input_id: "i-a",
            action: "prefetch",
            reason_code: "precise_local",
            reason_label: "本地精确定位完成",
            slices: [{ path: "src/worker.rs", start_line: 40, end_line: 44 }],
          },
        },
      ],
    }),
  );
  assert.match(text(ruleA), /已注入 1 段代码/);
  assert.match(text(ruleA), /本地精确定位完成/);

  const autoOff = renderToString(() =>
    ToolActivity({
      events: [
        {
          type: "prefetch.auto_off",
          data: {
            input_id: "i-ao",
            reason_code: "net_negative_auto_off",
            reason_label: "净收益为负，已自动关闭决策 API",
            reason: "近 3 轮预取净收益为负（覆盖 1 / 重复 2 / 未命中 2，净收益 -3），已自动关闭决策 API 分流",
          },
        },
        {
          type: "prefetch.completed",
          data: {
            input_id: "i-ao",
            action: "skipped",
            reason_code: "net_negative_auto_off",
            reason_label: "净收益为负，已自动关闭决策 API",
          },
        },
      ],
    }),
  );
  assert.match(text(autoOff), /净收益为负，已自动关闭决策 API/);
  assert.match(text(autoOff), /净收益 -3/);
});

test("run_code card separates JS completion from host outcomes, including deferred replay", () => {
  function summary(state: string, receipt: unknown, extra: Record<string, unknown> = {}) {
    const data = { name: "run_code", call_id: "rc", state, h_summary: { receipt }, ...extra };
    const events = [
      { type: "tool.state", data: { name: "run_code", call_id: "rc", state: "running", rationale: "执行检查" } },
      { type: "tool.state", data },
    ];
    assert.equal(toolActivity(events)[0].state, state);
    const html = renderToString(() => ToolActivity({ events }));
    return text(html.match(/<summary>([\s\S]*?)<\/summary>/)![1]);
  }
  const steps = [
    { tool: "bash", status: "failed", exit_code: 7 },
    { tool: "bash", status: "succeeded", exit_code: 0 },
  ];
  assert.match(
    summary("completed", { steps }, { replay_content_deferred: true }),
    /脚本完成 命令曾失败（退出码 7） · 执行检查/,
  );
  assert.match(summary("completed", { preflight: "failed", applied_writes: 1 }), /脚本完成 预检失败 · 已写入 1 次/);
  assert.match(
    summary("failed", { preflight: "skipped", applied_writes: 5, unchanged_writes: 1 }),
    /脚本失败 已写入 5 次 · 预检已跳过/,
  );
  assert.match(
    summary("completed", { steps: [{ tool: "verify_targets", status: "incomplete", exit_code: 0 }] }),
    /定向验证不完整/,
  );
  assert.match(summary("completed", { preflight: "not_run" }), /脚本完成 预检未运行/);
  for (const receipt of [undefined, { preflight: "passed" }, { steps: [{ tool: "bash", status: "unknown" }] }]) {
    const line = summary("completed", receipt, { output: JSON.stringify({ receipt: { steps } }) });
    assert.match(line, /完成 执行检查/);
    assert.doesNotMatch(line, /失败|跳过|已写入/);
  }
});
