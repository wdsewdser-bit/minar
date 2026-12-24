import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { cacheKeepaliveText } from "../src/cacheKeepaliveCore.ts";
import { formatElapsed, idleBackgroundNote, runActivity } from "../src/runStatusCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import { mergeSubagentItems, splitSubagents } from "../src/subagentCore.ts";
import {
  callInBackground,
  callRunEnded,
  getSessionTimelineProjection,
  orderMessagesByRun,
  turnFlow,
} from "../src/turnCore.ts";
import type { DurableEvent, SubagentItem } from "../src/types.ts";
import { lastRealRequestAtMs, runCacheRemainingMs } from "../src/usageCore.ts";
import { flatSource } from "./source.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { MessageList } = await vite.ssrLoadModule("/src/Messages.tsx");
const { SubagentButtons } = await vite.ssrLoadModule("/src/SubagentButton.tsx");
const { Thinking } = await vite.ssrLoadModule("/src/Thinking.tsx");

let n = 0;
const ev = (type: string, data: Record<string, unknown>, run_id?: string, at = 1000 + n): DurableEvent => {
  n += 1;
  return {
    event_id: "e" + n,
    stream_id: "s",
    seq: String(n),
    gseq: String(n),
    event_version: 1,
    at_ms: at,
    type,
    data,
    ...(run_id ? { run_id } : {}),
  } as DurableEvent;
};
const strip = (html: string) => html.replace(/<!--[^>]*-->/g, "");

test("run activity reads tool events without run_id after run.started", () => {
  n = 0;
  const base = [ev("run.started", { input_ids: [] }, "r1", 100)];
  const tool = ev("tool.state", { call_id: "c1", name: "run_code", state: "running" }, undefined, 200);
  assert.match(runActivity([...base, tool], "r1").activity, /^执行工具（/);
  const sub = ev("tool.state", { call_id: "c2", name: "subagent", state: "running" }, undefined, 210);
  assert.equal(runActivity([...base, sub], "r1").activity, "等待子代理");
  const settled = ev("tool.state", { call_id: "c1", name: "run_code", state: "completed" }, undefined, 300);
  const think = ev("message.part", { message_id: "m", kind: "reasoning", text: "嗯" }, "r1", 400);
  const r = runActivity([...base, tool, settled, think], "r1");
  assert.equal(r.activity, "思考中");
  assert.equal(r.lastOutputAtMs, 400);
  assert.equal(runActivity([...base, tool, settled], "r1", 3).activity, "等待3 个子代理");
  assert.equal(runActivity([], "r1").lastOutputAtMs, null);
  assert.equal(formatElapsed(1705), "28 分 25 秒");
  assert.equal(idleBackgroundNote(false, 9), "空闲 · 9 个子代理在后台运行");
  assert.equal(idleBackgroundNote(true, 9), null);
});

test("keepalive and usage bookkeeping do not refresh the last output time", () => {
  n = 0;
  const events = [
    ev("run.started", { input_ids: [] }, "r-wait", 100),
    ev("message.part", { message_id: "m", kind: "text", text: "等到点" }, "r-wait", 200),
    ev("cache.keepalive", { child_session_id: "s-subagent-1" }, undefined, 900),
    ev("usage.recorded", {}, undefined, 950),
    ev("context.usage", {}, "r-wait", 960),
  ];
  assert.equal(runActivity(events, "r-wait").lastOutputAtMs, 200);
  const next = ev("tool.state", { call_id: "c1", name: "run_code", state: "running" }, undefined, 1000);
  assert.equal(runActivity([...events, next], "r-wait").lastOutputAtMs, 1000);
});

test("subagent badge and list share one source", () => {
  const items = [
    { state: "running" },
    { state: "completed" },
    { state: "running" },
    { state: "interrupted" },
  ] as SubagentItem[];
  const g = splitSubagents(items);
  assert.equal(g.running.length, 2);
  assert.equal(g.finished.length, 2);
  const mobile = (running: number) => strip(renderToString(() => SubagentButtons({ running, total: 22, onOpen() {} })));
  const html = mobile(9);
  const btn = html.slice(html.indexOf("subagent-mobile-btn"));
  assert.match(btn, /class="subagent-pill">9</);
  assert.doesNotMatch(btn.slice(0, btn.indexOf("</button>")), />子代理</, "mobile button shows icon + badge only");
  assert.match(html, /aria-label="子代理：9 个运行中，共 22 个"/);
  assert.doesNotMatch(mobile(0), /subagent-pill/);
});

test("narrow layout: the mobile subagent button stays one row", () => {
  const css = flatSource("styles.css");
  const media = css.slice(css.indexOf(".mobile-only { display: inline-grid !important; }"));
  assert.match(media.slice(0, 2000), /\.subagent-mobile-btn\.mobile-only \{ display: inline-flex !important; \}/);
  assert.match(css, /\.subagent-mobile-btn \{[^}]*white-space: nowrap;[^}]*\}/);
  assert.match(css, /\.subagent-pill \{[^}]*height: 16px;/);
});

test("keepalive panel explains running turns and missing baselines", () => {
  assert.equal(
    cacheKeepaliveText({ reason: "turn_running", ttl_secs: 300 }),
    "回合进行中，缓存由真实请求维持 · TTL 300s",
  );
  assert.match(
    cacheKeepaliveText({ reason: "awaiting_baseline" }, { turnRunning: true }),
    /回合进行中，缓存由真实请求维持/,
  );
  const idle = cacheKeepaliveText({ reason: "awaiting_baseline", count: 0 });
  assert.doesNotMatch(idle, /已停止/);
  assert.match(idle, /服务重启后/);
  n = 0;
  const events = [
    ev("context.usage", {}, "r1", 1000),
    ev("usage.recorded", {}, "r1", 5000),
    ev("usage.recorded", {}, "r0", 9000),
  ];
  assert.equal(lastRealRequestAtMs(events, "r1"), 5000);
  assert.equal(runCacheRemainingMs(5000, 300, 65000), 240000);
  assert.equal(runCacheRemainingMs(null, 300, 1), null);
});

test("running turn keeps the newest reasoning outside the tool group", () => {
  n = 0;
  const events = [
    ev("message.part", { message_id: "m", kind: "reasoning", text: "a" }),
    ev("tool.state", { call_id: "t1", name: "run_code", state: "completed" }),
    ev("tool.state", { call_id: "t2", name: "run_code", state: "completed" }),
    ev("message.part", { message_id: "m", kind: "reasoning", text: "newest" }),
  ];
  assert.deepEqual(
    turnFlow(events).map((s) => s.kind),
    ["group"],
  );
  const live = turnFlow(events, { liveTail: true });
  assert.deepEqual(
    live.map((s) => s.kind),
    ["group", "reasoning"],
  );
  assert.equal((live[1] as { text: string }).text, "newest");
  const html = strip(renderToString(() => Thinking({ reasoning: "新的思考内容", live: true })));
  assert.doesNotMatch(html, / 字</); // 进行中没有真实 token 时不显示字数 / No char count while running
});

test("a reported blocker is an inline status, not a send error", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "Build it" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("message.finalized", { message_id: "u1", role: "user", text: "Build it" }, "r1"),
    ev("run.finished", { status: "failed", reason: "needs_human: 缺少签名密钥；已检查环境。" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  assert.equal(session.activeRunId, null);
  const html = strip(
    renderToString(() =>
      MessageList({
        session,
        live: [],
        noProvider: false,
        waiting: null,
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  assert.match(html, /class="inline-note" role="status">需要人工介入：缺少签名密钥；已检查环境。/);
  assert.equal(html.match(/需要人工介入/g)?.length, 1);
  assert.doesNotMatch(html, /发送失败|后续步骤失败|needs_human/);
});

test("safety-block retries and a model-confirmed block are inline timeline notes", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "Do it" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("message.finalized", { message_id: "u1", role: "user", text: "Do it" }, "r1"),
    ev(
      "provider.warning",
      { code: "SAFETY_BLOCK_RETRY", message: "回复被安全分类器拦截，正在自动重试（第 1 次） / Reply blocked" },
      "r1",
    ),
    ev(
      "provider.warning",
      { code: "SAFETY_BLOCK_RETRY", message: "回复被安全分类器拦截，正在自动重试（第 2 次） / Reply blocked" },
      "r1",
    ),
    ev("run.finished", { status: "failed", reason: "safety_block: 请求涉及窃取凭据。" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const html = strip(
    renderToString(() =>
      MessageList({
        session,
        live: [],
        noProvider: false,
        waiting: null,
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  assert.match(html, /回复被安全分类器拦截，正在自动重试（第 1 次）/);
  assert.match(html, /回复被安全分类器拦截，正在自动重试（第 2 次）/);
  assert.match(html, /class="inline-note" role="status">模型确认拦截：请求涉及窃取凭据。/);
  assert.doesNotMatch(html, /发送失败|后续步骤失败|safety_block/);
});

test("exhausted safety retries show the stop notice", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "Do it" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("message.finalized", { message_id: "u1", role: "user", text: "Do it" }, "r1"),
    ev(
      "provider.warning",
      { code: "SAFETY_BLOCK_RETRY_EXHAUSTED", message: "连续被拦截 4 次，已停止自动重试 / Blocked 4 times" },
      "r1",
    ),
    ev("run.finished", { status: "succeeded", reason: "succeeded" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const html = strip(
    renderToString(() =>
      MessageList({
        session,
        live: [],
        noProvider: false,
        waiting: null,
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  assert.match(html, /连续被拦截 4 次，已停止自动重试/);
  assert.doesNotMatch(html, /Blocked 4 times/);
});

test("late-finalized message of the previous run stays above the next turn", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u26", input_id: "i26", text: "q26" }),
    ev("run.started", { input_ids: ["i26"] }, "r26"),
    ev("run.finished", { status: "succeeded" }, "r26"),
    ev("input.enqueued", { message_id: "u27", input_id: "i27", text: "q27" }),
    ev(
      "message.finalized",
      { message_id: "a26", role: "assistant", text: "answer 26", reasoning: "old thinking", raw_thinking_tokens: 784 },
      "r26",
    ),
    ev("run.started", { input_ids: ["i27"] }, "r27"),
    ev("tool.state", { call_id: "t1", name: "run_code", state: "running" }),
    ev("message.part", { message_id: "m27", kind: "reasoning", text: "live thinking" }, "r27"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const order = orderMessagesByRun(
    session.messages,
    session.events,
    getSessionTimelineProjection(session.events).runIdsByUserTurn,
  ).map((m) => m.message_id);
  assert.ok(order.indexOf("a26") < order.indexOf("u27"), order.join(","));
  const html = strip(
    renderToString(() =>
      MessageList({
        session: { ...session, activeRunId: "r27" },
        live: [],
        noProvider: false,
        waiting: { seconds: 1705, phase: null, activity: "思考中", lastOutputSeconds: 3 },
        idleNote: null,
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  const a26 = html.indexOf('data-message-id="a26"');
  const u27 = html.indexOf('data-message-id="u27"');
  assert.ok(a26 >= 0 && u27 > a26, "previous answer renders before the next input");
  assert.ok(html.indexOf("live thinking") > u27, "the running turn's thinking renders under its own input");
  assert.match(html, /回合已运行 28 分 25 秒/);
  assert.match(html, /class="run-activity">思考中/);
  assert.match(html, /最后输出 3 秒前/);
});

test("late user row of an earlier run (input outside the window) also moves up", () => {
  n = 0;
  const events = [
    ev("run.started", { input_ids: ["i26"] }, "r26"),
    ev("input.enqueued", { message_id: "u27", input_id: "i27", text: "q27" }),
    ev("message.finalized", { message_id: "u26", role: "user", text: "q26" }, "r26"),
    ev("message.finalized", { message_id: "a26", role: "assistant", text: "answer 26" }, "r26"),
    ev("run.started", { input_ids: ["i27"] }, "r27"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const s = state.sessions.s;
  assert.deepEqual(
    orderMessagesByRun(s.messages, s.events, getSessionTimelineProjection(s.events).runIdsByUserTurn).map(
      (m) => m.message_id,
    ),
    ["u26", "a26", "u27"],
  );
});

test("run-33 replay renders live reasoning after a tool that followed a queued input", () => {
  // Minimal SQLite replay: original seq/gseq and relationships, anonymized IDs and display text.
  const timeline: DurableEvent[] = JSON.parse(
    readFileSync(new URL("./fixtures/streaming-reasoning-run-33.json", import.meta.url), "utf8"),
  );
  const state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "test",
    baseline: {
      subscriptionKey: "session",
      sessionIds: ["session"],
      cutGseq: timeline.at(-1)!.gseq,
      timeline,
      liveBlocks: [],
    },
  });
  const session = state.sessions.session;
  assert.equal(session.activeRunId, "run-33");
  const html = strip(
    renderToString(() =>
      MessageList({
        session,
        live: [],
        noProvider: false,
        waiting: { seconds: 632, phase: null, lastOutputSeconds: 3 },
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  const first = html.indexOf("first tool</span>");
  const queued = html.indexOf('data-message-id="queued"');
  const second = html.indexOf("second tool</span>");
  const thinking = html.indexOf("进行中 · After second tool: streaming reasoning.");
  const status = html.indexOf('class="run-status"');
  assert.match(html, /已排队/);
  assert.ok(
    first >= 0 && first < queued && queued < second,
    `the queued card stays between the tools: ${first}, ${queued}, ${second}`,
  );
  assert.ok(
    second < thinking && thinking < status,
    `the live thinking summary follows the second tool, before the status bar: ${second}, ${thinking}, ${status}`,
  );
});

test("mid-run inputs only split display, preserving tool lifecycles and adjacent answer chunks", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { input_id: "i1", message_id: "u1" }),
    ev("run.started", { input_ids: ["i1"], run_id: "r1" }),
    ev("tool.state", { call_id: "c", name: "run_code", state: "running" }),
    ev("message.part", { message_id: "m", kind: "text", text: '正文<note kind="fact">内部' }, "r1"),
    ev("input.enqueued", { input_id: "i2", message_id: "u2", requested_delivery: "steer" }),
    ev("tool.state", { call_id: "c", name: "run_code", state: "completed" }),
    ev("message.part", { message_id: "m", kind: "text", text: "记录</note>" }, "r1"),
    ev("tool.state", { call_id: "d", name: "run_code", state: "completed" }),
    ev("message.part", { message_id: "m", kind: "reasoning", text: "继续分析" }, "r1"),
  ];
  const layout = getSessionTimelineProjection([...events].reverse());
  assert.deepEqual([...layout.byOwner.keys()], ["u1"]);
  assert.deepEqual(layout.byAnchor.get("u1"), [events[2], events[3], events[5], events[6]]);
  assert.deepEqual(layout.byAnchor.get("u2"), events.slice(7));
  assert.deepEqual(turnFlow(layout.byAnchor.get("u1")!).at(-1), {
    kind: "text",
    key: "4",
    text: "正文",
    messageId: "m",
  });
  assert.equal(layout.runningAnchorByRun.get("r1"), "u2");
});

test("a notification queued before run.started does not take the run's tools, which carry no run_id", () => {
  // 线上回放（run-51）：思考分片带 run_id，tool.state 不带；回合开始前排队的通知不能把工具领走。
  n = 0;
  const events = [
    ev("input.enqueued", { input_id: "i1", message_id: "u1", requested_delivery: "steer" }),
    ev("run.finished", { run_id: "r0", status: "completed" }, "r0"),
    ev("input.enqueued", { input_id: "j1", message_id: "notice", role: "system_notification" }),
    ev("run.started", { input_ids: ["i1"], run_id: "r1" }, "r1"),
    ev("message.part", { message_id: "m", kind: "reasoning", text: "先看代码" }, "r1"),
    ev("tool.state", { call_id: "c", name: "run_code", state: "running" }),
    ev("tool.state", { call_id: "c", name: "run_code", state: "completed" }),
    ev("message.part", { message_id: "m", kind: "reasoning", text: "再跑测试" }, "r1"),
    ev("tool.state", { call_id: "d", name: "run_code", state: "completed" }),
    ev("message.part", { message_id: "m", kind: "reasoning", text: "正在想下一步" }, "r1"),
  ];
  const layout = getSessionTimelineProjection(events);
  assert.deepEqual([...layout.byAnchor.keys()], ["u1"]);
  assert.deepEqual(layout.byAnchor.get("u1"), events.slice(4));
  assert.equal(layout.runningAnchorByRun.get("r1"), "u1");
  const flow = turnFlow(layout.byAnchor.get("u1")!, { liveTail: true });
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["group", "reasoning"],
  );
  assert.deepEqual(flow.at(-1), { kind: "reasoning", key: "10", text: "正在想下一步", messageId: "m" });
  const group = flow[0] as Extract<(typeof flow)[number], { kind: "group" }>;
  assert.deepEqual(
    group.items.map((s) => s.kind),
    ["reasoning", "tool", "reasoning", "tool"],
  );
});

test("idle session keeps server-reported background children running", () => {
  const items = mergeSubagentItems(
    [{ child_id: "c1", call_id: "k1", state: "running", background: true, child_session: true } as SubagentItem],
    [],
    true,
  );
  assert.equal(splitSubagents(items).running.length, 1);
});

test("idle main session with background children shows a status line", () => {
  const html = strip(
    renderToString(() =>
      MessageList({
        session: null,
        live: [],
        noProvider: false,
        waiting: null,
        idleNote: "空闲 · 9 个子代理在后台运行",
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
  assert.match(html, /空闲 · 9 个子代理在后台运行/);
});

const renderSession = (events: DurableEvent[], activeRunId: string | null) => {
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  return strip(
    renderToString(() =>
      MessageList({
        session: { ...state.sessions.s, activeRunId },
        live: [],
        noProvider: false,
        waiting: null,
        idleNote: null,
        unsupported: () => false,
        onConfigure() {},
        onPin() {},
        onRevert() {},
        onLoadFull() {},
        onSkipPrefetch: async () => {},
        onFeedback() {},
      }),
    ),
  );
};

// 线上：部署重启打断了回合，工具没收到结束事件；会话随后开始新回合，历史里那个工具一直转圈。
test("a tool left running by an interrupted run stops spinning once another run starts", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("tool.state", { call_id: "old", name: "run_code", state: "running" }),
    ev("run.finished", { status: "interrupted" }, "r1"),
    ev("input.enqueued", { message_id: "u2", input_id: "i2", text: "q2" }),
    ev("run.started", { input_ids: ["i2"] }, "r2"),
    ev("tool.state", { call_id: "new", name: "run_code", state: "running" }),
  ];
  const calls = getSessionTimelineProjection(events).callRuns;
  assert.equal(calls.get("old"), "r1");
  assert.equal(calls.get("new"), "r2");
  assert.equal(callRunEnded(calls, "old", "r2"), true);
  assert.equal(callRunEnded(calls, "new", "r2"), false);
  assert.equal(callRunEnded(calls, "new", null), true, "an idle session has nothing running");
  assert.equal(callRunEnded(calls, "never-seen", "r2"), false, "a call with no known run is left alone");
  const html = renderSession(events, "r2");
  const next = html.indexOf('data-message-id="u2"');
  assert.ok(next > 0);
  assert.ok(
    !/tool-card[^"]*is-running/.test(html.slice(0, next)),
    "the interrupted run's tool must not show a running dot",
  );
  assert.match(html.slice(0, next), /已中断/);
  assert.ok(/tool-card[^"]*is-running/.test(html.slice(next)), "the running run's tool still shows a running dot");
});

test("quota wrap shows one turn-level note without cancelling background output", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "original" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("message.finalized", { message_id: "m1", role: "assistant", text: "first fragment" }, "r1"),
    ev("message.finalized", { message_id: "m2", role: "assistant", text: "second fragment" }, "r1"),
    ev("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    ev("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "running",
      background: true,
      call_id: "long",
      origin_run_id: "r1",
    }),
    ev("run.finished", { status: "cancelled", reason: "quota_paused" }, "r1"),
    ev("input.enqueued", { message_id: "u2", input_id: "i2", text: "second turn" }),
    ev("run.started", { input_ids: ["i2"] }, "r2"),
    ev("message.finalized", { message_id: "m3", role: "assistant", text: "normal stop" }, "r2"),
    ev("run.finished", { status: "cancelled", reason: "user_cancelled" }, "r2"),
    ev("input.enqueued", {
      role: "system_notification",
      message_id: "receipt",
      input_id: "i3",
      text: "daemon failed, exit code 1",
      notification: { kind: "daemon", status: "failed", exit_code: 1 },
    }),
  ];
  const html = renderSession(events, null);
  assert.equal(html.match(/旧回合已因额度收尾/g)?.length, 1);
  assert.equal(html.match(/已中断/g)?.length, 1, "only the manual stop retains its interruption badge");
  assert.match(html, /后台运行中/);
  assert.match(html, /daemon failed, exit code 1/);
  assert.match(html, /first fragment/);
  assert.match(html, /second fragment/);
  const pausedWithoutOutput = renderSession(events.slice(0, 2).concat(events[6]!), null);
  assert.match(pausedWithoutOutput, /旧回合已因额度收尾/);
});

test("a tool handed to the background by a steer shows as running in the background, not interrupted", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    ev("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "running",
      background: true,
      call_id: "long",
      origin_run_id: "r1",
    }),
    ev("run.finished", { status: "succeeded" }, "r1"),
    ev("input.enqueued", { message_id: "u2", input_id: "i2", text: "插话" }),
    ev("run.started", { input_ids: ["i2"] }, "r2"),
  ];
  assert.equal(callInBackground(getSessionTimelineProjection(events).backgroundCalls, "long"), true);
  const html = renderSession(events, "r2");
  assert.doesNotMatch(html, /已中断/);
  assert.match(html, /后台运行中/);
  // 会话空闲时也一样：作业还在跑。 / The same while the session is idle: the job is still running.
  const idle = renderSession([...events, ev("run.finished", { status: "succeeded" }, "r2")], null);
  assert.doesNotMatch(idle, /已中断/);
  assert.match(idle, /后台运行中/);
  // 作业没等到结果就没了（比如服务重启）：回到“已中断”。 / The job is gone without a result, as after a restart: interrupted again.
  const lost = [
    ...events,
    ev("job.changed", { job_id: "j1", kind: "run_code", state: "interrupted", background: true, call_id: "long" }),
  ];
  assert.equal(callInBackground(getSessionTimelineProjection(lost).backgroundCalls, "long"), false);
  assert.match(renderSession(lost, "r2"), /已中断/);
  // 作业跑完，工具拿到结果。 / The job finishes and the tool gets its result.
  const done = [
    ...events,
    ev("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
    ev("job.changed", { job_id: "j1", kind: "run_code", state: "succeeded", background: true, call_id: "long" }),
  ];
  const finished = renderSession(done, "r2");
  assert.doesNotMatch(finished, /已中断|后台运行中/);
  // 结果在下一回合进行中才到：仍记在原来那次调用上，下一回合结束后也不会变回“已中断”。
  // The result lands while the next run is open: it stays on the original call, and the tool is not interrupted once that run ends.
  const toolStates = (owner: string, list: DurableEvent[]) =>
    (getSessionTimelineProjection(list).byOwner.get(owner) ?? []).filter((e) => e.type === "tool.state").length;
  assert.equal(toolStates("u1", done), 2);
  assert.equal(toolStates("u2", done), 0);
  assert.equal(getSessionTimelineProjection(done).callRuns.get("long"), "r1");
  assert.doesNotMatch(
    renderSession([...done, ev("run.finished", { status: "succeeded" }, "r2")], null),
    /已中断|后台运行中/,
  );
});

test("an older handoff whose job event has no call id still gets its result on the original call", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    ev("job.changed", { job_id: "j1", kind: "run_code", state: "running", background: true, origin_run_id: "r1" }),
    ev("run.finished", { status: "succeeded" }, "r1"),
    ev("input.enqueued", { message_id: "u2", input_id: "i2", text: "插话" }),
    ev("run.started", { input_ids: ["i2"] }, "r2"),
    ev("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
    ev("job.changed", { job_id: "j1", kind: "run_code", state: "succeeded", background: true, origin_run_id: "r1" }),
    ev("run.finished", { status: "succeeded" }, "r2"),
  ];
  const toolStates = (owner: string, list: DurableEvent[]) =>
    (getSessionTimelineProjection(list).byOwner.get(owner) ?? []).filter((e) => e.type === "tool.state").length;
  assert.equal(toolStates("u1", events), 2);
  assert.equal(toolStates("u2", events), 0);
  assert.doesNotMatch(renderSession(events, null), /已中断/);
  // 下一回合里重新开始的同名调用是新的一次调用，留在下一回合。 / A call that starts again under the same id in the next run is a new call and stays there.
  const reused = [
    ...events.slice(0, 7),
    ev("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    ev("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
  ];
  assert.equal(toolStates("u1", reused), 1);
  assert.equal(toolStates("u2", reused), 2);
});

test("a message arriving mid-run does not mark the run's earlier tool as interrupted", () => {
  n = 0;
  const events = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    ev("input.enqueued", { message_id: "u2", input_id: "i2", text: "还有一件事" }),
    ev("tool.state", { call_id: "after", name: "run_code", state: "running" }),
  ];
  const calls = getSessionTimelineProjection(events).callRuns;
  assert.equal(calls.get("long"), "r1");
  assert.equal(calls.get("after"), "r1");
  assert.equal(callRunEnded(calls, "long", "r1"), false);
  const html = renderSession(events, "r1");
  const next = html.indexOf('data-message-id="u2"');
  assert.ok(next > 0);
  assert.ok(/tool-card[^"]*is-running/.test(html.slice(0, next)), "the first block's tool is still running");
});

// 线上：回合运行中到达的系统通知一直停在时间线末尾，没有任何说明。
test("a notification waiting behind a running turn says it is queued until its own run starts", () => {
  n = 0;
  const waiting = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("tool.state", { call_id: "c1", name: "run_code", state: "running" }),
    ev("input.enqueued", {
      message_id: "jn1",
      input_id: "n1",
      role: "system_notification",
      text: "后台守护命令 bench 已结束",
    }),
  ];
  assert.match(getSessionTimelineProjection(waiting).inputDelivery.get("jn1")?.label ?? "", /已排队/);
  const html = renderSession(waiting, "r1");
  assert.match(html.slice(html.indexOf('data-message-id="jn1"')), /已排队 · 当前工具结束后处理/);
  const started = [
    ...waiting,
    ev("run.finished", { status: "succeeded" }, "r1"),
    ev("run.started", { input_ids: ["n1"] }, "r2"),
  ];
  assert.equal(getSessionTimelineProjection(started).inputDelivery.get("jn1"), undefined);
  assert.ok(!renderSession(started, "r2").includes("已排队"));
});

test("account switch removes only the old quota card and keeps the streaming reply", () => {
  n = 0;
  const waiting = [
    ev("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    ev("run.started", { input_ids: ["i1"] }, "r1"),
    ev("input.enqueued", {
      message_id: "old",
      input_id: "old-in",
      role: "system_notification",
      text: "old account wrap",
    }),
    ev("message.part", { message_id: "assistant", kind: "text", text: "still working" }, "r1"),
  ];
  assert.match(renderSession(waiting, "r1"), /old account wrap/);
  const cancelled = [
    ...waiting,
    ev("input.cancelled", { input_id: "old-in", message_id: "old", reason: "quota_account_switched" }),
    ev("input.enqueued", {
      message_id: "fresh",
      input_id: "fresh-in",
      role: "system_notification",
      text: "new account wrap",
    }),
  ];
  const projected = getSessionTimelineProjection(cancelled);
  assert.equal(projected.inputDelivery.has("old"), false);
  assert.equal(projected.runningAnchorByRun.get("r1"), "u1");
  assert.equal(projected.inputDelivery.has("fresh"), true);
  const html = renderSession(cancelled, "r1");
  assert.doesNotMatch(html, /old account wrap/);
  assert.match(html, /still working/);
  assert.match(html, /new account wrap/);
});
