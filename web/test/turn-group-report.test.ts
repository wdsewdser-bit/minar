import assert from "node:assert/strict";
import test from "node:test";
import { renderToString } from "solid-js/web";
import solidPlugin from "vite-plugin-solid";
import { turnFlow } from "../src/turnCore.ts";
import type { DurableEvent, SessionView } from "../src/types.ts";
import { isFoldOpen, setFoldOpen } from "../src/uiCore.ts";
import { createServer } from "./viteServer.ts";

const ev = (seq: number, type: string, data: Record<string, unknown>, run_id = "r1"): DurableEvent =>
  ({
    event_id: String(seq),
    gseq: String(seq),
    seq: String(seq),
    stream_id: "s1",
    run_id,
    event_version: 1,
    at_ms: seq,
    type,
    data,
  }) as unknown as DurableEvent;

const vite = await createServer({
  configFile: false,
  root: new URL("..", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"),
  appType: "custom",
  plugins: [solidPlugin({ ssr: true })],
  ssr: { noExternal: true },
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});

test.after(async () => {
  await vite.close();
});

const { ReplayTimeline } = await vite.ssrLoadModule("/test/replay/ReplayTimeline.tsx");

function makeSession(events: DurableEvent[]): SessionView {
  return {
    id: "s1",
    title: "test",
    created_at_ms: 1,
    updated_at_ms: 2,
    running: false,
    liveBlocks: {},
    events,
    messages: [{ message_id: "u1", role: "user", text: "请检查代码", created_at_ms: 1 }],
  } as unknown as SessionView;
}

test("turnFlow groups consecutive tool+reasoning and separates on report and text", () => {
  const events = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "message.part", { message_id: "m1", kind: "reasoning", text: "先定位文件" }),
    ev(4, "tool.state", { call_id: "c1", name: "glob", state: "completed", rationale: "搜索相关源码" }),
    ev(5, "tool.state", { call_id: "c2", name: "read", state: "completed", rationale: "读取核心逻辑" }),
    ev(6, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "running",
      arguments: { text: "已完成定位，准备修改。" },
    }),
    ev(7, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "completed",
      arguments: { text: "已完成定位，准备修改。" },
      output: "ok",
    }),
    ev(8, "tool.state", { call_id: "c3", name: "edit", state: "completed", rationale: "修复边界条件" }),
    ev(9, "tool.state", { call_id: "c4", name: "bash", state: "completed", rationale: "运行单元测试" }),
    ev(10, "message.part", { message_id: "m1", kind: "text", text: "全部完成。" }),
  ];

  const flow = turnFlow(events);
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["group", "report", "group", "text"],
  );
  assert.equal((flow[0] as { callId: string }).callId, "c1");
  assert.equal((flow[0] as { items: unknown[] }).items.length, 3);
  assert.equal((flow[1] as { text: string }).text, "已完成定位，准备修改。");
  assert.equal((flow[2] as { callId: string }).callId, "c3");
  assert.equal((flow[2] as { items: unknown[] }).items.length, 2);
});

test("streaming append preserves group callId key and fold open state", () => {
  const base = [
    ev(1, "tool.state", { call_id: "c_first", name: "read", state: "completed", rationale: "读取配置" }),
    ev(2, "tool.state", { call_id: "c_second", name: "grep", state: "running", rationale: "搜索引用" }),
  ];
  const flow1 = turnFlow(base);
  assert.equal(flow1[0].kind, "group");
  const foldKey = "group:" + (flow1[0] as { callId: string }).callId;
  assert.equal(foldKey, "group:c_first");
  setFoldOpen(foldKey, true);
  assert.equal(isFoldOpen(foldKey), true);

  const appended = [
    ...base,
    ev(3, "message.part", { message_id: "m1", kind: "reasoning", text: "继续分析" }),
    ev(4, "tool.state", { call_id: "c_third", name: "bash", state: "running", rationale: "执行测试" }),
  ];
  const flow2 = turnFlow(appended);
  assert.equal(flow2[0].kind, "group");
  assert.equal("group:" + (flow2[0] as { callId: string }).callId, foldKey);
  assert.equal(isFoldOpen(foldKey), true);
  setFoldOpen(foldKey, false);
});

test("renders report outside group as progress text (not tool card), and old sessions without report group normally", () => {
  const eventsWithReport = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "message.part", { message_id: "m1", kind: "reasoning", text: "思考中" }),
    ev(4, "tool.state", { call_id: "c1", name: "read", state: "completed", rationale: "读取文件 A" }),
    ev(5, "tool.state", { call_id: "c2", name: "grep", state: "completed", rationale: "搜索符号 B" }),
    ev(6, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "completed",
      arguments: { text: "已找到问题根因，接下来运行测试。" },
      output: "ok",
    }),
    ev(7, "message.part", { message_id: "m1", kind: "text", text: "已修复。" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: makeSession(eventsWithReport) }));
  assert.match(html, /class="fold act flow-group"/);
  assert.match(html, /2 步/);
  assert.match(html, /搜索符号 B/);
  assert.match(html, /class="flow-report"[^>]*>[\s\S]*?已找到问题根因，接下来运行测试。/);
  assert.ok(!/<span class="k" title="report">/.test(html), "report must not render as a tool-card");

  // Legacy session without any report
  const legacyEvents = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "message.part", { message_id: "m1", kind: "reasoning", text: "旧会话思考" }),
    ev(4, "tool.state", { call_id: "old1", name: "read", state: "completed", rationale: "旧会话读文件" }),
    ev(5, "tool.state", { call_id: "old2", name: "edit", state: "completed", rationale: "旧会话改代码" }),
    ev(6, "message.part", { message_id: "m1", kind: "text", text: "完成。" }),
  ];
  const legacyHtml = renderToString(() => ReplayTimeline({ session: makeSession(legacyEvents) }));
  assert.match(legacyHtml, /class="fold act flow-group"/);
  assert.match(legacyHtml, /2 步/);
  assert.match(legacyHtml, /旧会话改代码/);
});

test("failed tools mark group header and interactive tools stay visible outside collapsed group", () => {
  const events = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "message.part", { message_id: "m1", kind: "text", text: "开始执行。" }),
    ev(4, "tool.state", { call_id: "c1", name: "bash", state: "failed", rationale: "运行构建失败", error: "exit 1" }),
    ev(5, "tool.state", { call_id: "c2", name: "edit", state: "pending", rationale: "等待用户确认修改" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: makeSession(events) }));
  assert.match(html, /class="fold act flow-group is-failed"/);
  assert.match(html, /1 项失败/);
  assert.match(html, /class="flow-group-alerts"[\s\S]*?等待用户确认修改/);
});

import { createSignal } from "solid-js";
import { resolveGroupFoldKey } from "../src/turnCore.ts";

test("resolveGroupFoldKey preserves group key when earlier tool is prepended during resync", () => {
  const liveGroupKeys = new Map<string, string>();
  const key1 = resolveGroupFoldKey(["c1", "c2"], liveGroupKeys);
  assert.equal(key1, "group:c1");
  setFoldOpen(key1, true);
  assert.equal(isFoldOpen(key1), true);

  // Resync inserts c0 before c1
  const key2 = resolveGroupFoldKey(["c0", "c1", "c2"], liveGroupKeys);
  assert.equal(key2, "group:c1");
  assert.equal(isFoldOpen(key2), true);
  setFoldOpen(key2, false);
});

test("turnFlow with isPinnedOutside keeps standalone-expanded item outside group while keeping in-group items inside", () => {
  const events = [
    ev(1, "message.part", { message_id: "m1", kind: "reasoning", text: "独立思考" }),
    ev(2, "tool.state", { call_id: "c1", name: "read", state: "completed", rationale: "读 A" }),
    ev(3, "tool.state", { call_id: "c2", name: "grep", state: "completed", rationale: "搜 B" }),
    ev(4, "message.part", { message_id: "m1", kind: "reasoning", text: "组内思考" }),
    ev(5, "tool.state", { call_id: "c3", name: "edit", state: "completed", rationale: "改 C" }),
  ];

  // m1@1 was expanded outside; m1@4 was expanded inside
  const pinned = new Set(["1"]);
  const flow = turnFlow(events, {
    isPinnedOutside: (seg) => seg.kind === "reasoning" && pinned.has(seg.key),
  });
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["reasoning", "group"],
  );
  assert.equal((flow[0] as { text: string }).text, "独立思考");
  assert.equal((flow[1] as { items: unknown[] }).items.length, 4);
});
