import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { resolveGroupFoldKey, turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { isFoldOpen, setFoldOpen } from "../../src/lib/foldState.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, SessionView } from "../../src/types.ts";
import { event, runEvent } from "../helpers/events.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, openTools } = await ssrServer();

const { ReplayTimeline } = await load("/test/replay/ReplayTimeline.tsx");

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
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }),
    runEvent(3, "message.part", { message_id: "m1", kind: "reasoning", text: "先定位文件" }),
    runEvent(4, "tool.state", { call_id: "c1", name: "glob", state: "completed", rationale: "搜索相关源码" }),
    runEvent(5, "tool.state", { call_id: "c2", name: "read", state: "completed", rationale: "读取核心逻辑" }),
    runEvent(6, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "running",
      arguments: { text: "已完成定位，准备修改。" },
    }),
    runEvent(7, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "completed",
      arguments: { text: "已完成定位，准备修改。" },
      output: "ok",
    }),
    runEvent(8, "tool.state", { call_id: "c3", name: "edit", state: "completed", rationale: "修复边界条件" }),
    runEvent(9, "tool.state", { call_id: "c4", name: "bash", state: "completed", rationale: "运行单元测试" }),
    runEvent(10, "message.part", { message_id: "m1", kind: "text", text: "全部完成。" }),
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
    runEvent(1, "tool.state", { call_id: "c_first", name: "read", state: "completed", rationale: "读取配置" }),
    runEvent(2, "tool.state", { call_id: "c_second", name: "grep", state: "running", rationale: "搜索引用" }),
  ];
  const flow1 = turnFlow(base);
  assert.equal(flow1[0].kind, "group");
  const foldKey = "group:" + (flow1[0] as { callId: string }).callId;
  assert.equal(foldKey, "group:c_first");
  setFoldOpen(foldKey, true);
  assert.equal(isFoldOpen(foldKey), true);

  const appended = [
    ...base,
    runEvent(3, "message.part", { message_id: "m1", kind: "reasoning", text: "继续分析" }),
    runEvent(4, "tool.state", { call_id: "c_third", name: "bash", state: "running", rationale: "执行测试" }),
  ];
  const flow2 = turnFlow(appended);
  assert.equal(flow2[0].kind, "group");
  assert.equal("group:" + (flow2[0] as { callId: string }).callId, foldKey);
  assert.equal(isFoldOpen(foldKey), true);
  setFoldOpen(foldKey, false);
});

test("renders report outside group as progress text (not tool card), and old sessions without report group normally", () => {
  const eventsWithReport = [
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }),
    runEvent(3, "message.part", { message_id: "m1", kind: "reasoning", text: "Thinking" }),
    runEvent(4, "tool.state", { call_id: "c1", name: "read", state: "completed", rationale: "Read a file A" }),
    runEvent(5, "tool.state", { call_id: "c2", name: "grep", state: "completed", rationale: "搜索符号 B" }),
    runEvent(6, "tool.state", {
      call_id: "rep1",
      name: "report",
      state: "completed",
      arguments: { text: "已找到问题根因，接下来运行测试。" },
      output: "ok",
    }),
    runEvent(7, "message.part", { message_id: "m1", kind: "text", text: "已修复。" }),
  ];
  openTools(eventsWithReport);
  const html = renderToString(() => ReplayTimeline({ session: makeSession(eventsWithReport) }));
  assert.match(html, /class="fold act flow-group"/);
  assert.match(html, /2 actions/);
  assert.match(html, /搜索符号 B/);
  assert.match(html, /class="flow-report"[^>]*>[\s\S]*?已找到问题根因，接下来运行测试。/);
  assert.ok(!/<span class="k" title="report">/.test(html), "report must not render as a tool-card");

  // Legacy session without any report
  const legacyEvents = [
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }),
    runEvent(3, "message.part", { message_id: "m1", kind: "reasoning", text: "旧会话思考" }),
    runEvent(4, "tool.state", { call_id: "old1", name: "read", state: "completed", rationale: "旧会话读文件" }),
    runEvent(5, "tool.state", { call_id: "old2", name: "edit", state: "completed", rationale: "旧会话改代码" }),
    runEvent(6, "message.part", { message_id: "m1", kind: "text", text: "Finished." }),
  ];
  const legacyHtml = renderToString(() => ReplayTimeline({ session: makeSession(legacyEvents) }));
  assert.match(legacyHtml, /class="fold act flow-group"/);
  assert.match(legacyHtml, /2 actions/);
  assert.match(legacyHtml, /旧会话改代码/);
});

test("failed tools mark group header and interactive tools stay visible outside collapsed group", () => {
  const events = [
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }),
    runEvent(3, "message.part", { message_id: "m1", kind: "text", text: "开始执行。" }),
    runEvent(4, "tool.state", {
      call_id: "f1",
      name: "bash",
      state: "failed",
      rationale: "运行构建失败",
      error: "exit 1",
    }),
    runEvent(5, "tool.state", { call_id: "f2", name: "edit", state: "pending", rationale: "等待用户确认修改" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: makeSession(events) }));
  assert.match(html, /class="fold act flow-group is-failed"/);
  assert.match(html, /1 failed/);
  assert.match(html, /class="flow-group-alerts"[\s\S]*?等待用户确认修改/);
});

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
    runEvent(1, "message.part", { message_id: "m1", kind: "reasoning", text: "独立思考" }),
    runEvent(2, "tool.state", { call_id: "c1", name: "read", state: "completed", rationale: "read A" }),
    runEvent(3, "tool.state", { call_id: "c2", name: "grep", state: "completed", rationale: "搜 B" }),
    runEvent(4, "message.part", { message_id: "m1", kind: "reasoning", text: "组内思考" }),
    runEvent(5, "tool.state", { call_id: "c3", name: "edit", state: "completed", rationale: "改 C" }),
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

test("an input during a turn belongs to that turn once", () => {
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
  const { inputDelivery, runIdsByUserTurn } = getSessionTimelineProjection(history);
  assert.deepEqual(inputDelivery.get("u2"), { label: "Added to the running turn", runId: "run" });
  assert.match(
    inputDelivery.get("u3")!.label,
    /Interrupt · delivered as soon as the output has stopped, running tools go on in the background/,
  );
  assert.deepEqual([...runIdsByUserTurn], [["u1", "run"]]);
});

test("an input that was taken and then finished is one card, live and on replay", () => {
  const timeline = [
    event(1, "input.enqueued", { message_id: "u", text: "hello" }),
    event(2, "message.finalized", { message_id: "u", role: "user", text: "hello" }),
  ];
  let state = createInitialState();
  for (const e of timeline) state = reduceState(state, { type: "event.received", event: e });
  assert.equal(state.sessions.s.messages.length, 1);
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: { timeline, liveBlocks: [], subscriptionKey: "x", cutGseq: "2" } as any,
  });
  assert.equal(state.sessions.s.messages.length, 1);
});

test("an input stays at once and on replay when its turn failed or was interrupted", () => {
  let s = createInitialState();
  const event = (n: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    event_id: "e" + n,
    stream_id: "s",
    gseq: String(n),
    seq: String(n),
    type,
    event_version: 1,
    at_ms: n,
    run_id,
    data,
  });
  for (const e of [
    event(1, "input.enqueued", { input_id: "i", message_id: "u", text: "keep this" }),
    event(2, "run.started", {}, "r"),
    event(3, "run.finished", { status: "failed", reason: "API key missing" }, "r"),
    event(4, "message.finalized", { message_id: "a", role: "assistant", text: "", finish: "error" }, "r"),
  ])
    s = reduceState(s, { type: "event.received", event: e });
  assert.equal(s.sessions.s.messages[0].text, "keep this");
  assert.equal(s.sessions.s.messages[1].status, "failed");
  assert.equal(s.sessions.s.messages[1].failureReason, "API key missing");
  s = reduceState(s, {
    type: "event.received",
    event: event(
      5,
      "message.finalized",
      { message_id: "b", role: "assistant", text: "partial", finish: "cancelled" },
      "r2",
    ),
  });
  assert.equal(s.sessions.s.messages[2].status, "cancelled");
});
