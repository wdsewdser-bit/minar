import assert from "node:assert/strict";
import test from "node:test";
import { renderToString } from "solid-js/web";
import solidPlugin from "vite-plugin-solid";
import { createModalHistory, MODAL_STATE_KEY, modalSerial } from "../src/modalHistory.ts";
import {
  SLOT_ESTIMATE_PX,
  SLOT_INITIAL_TAIL,
  SLOT_KEEP_TAIL,
  SlotWindow,
  slotInitiallyMounted,
  slotPinned,
  slotScrollAdjust,
} from "../src/renderWindow.ts";
import { subagentDisplayState, subagentFailureText } from "../src/subagentCore.ts";
import { groupTimeline, timelineMark } from "../src/toolTimeline.ts";
import { runTruncationReason, turnTruncation } from "../src/truncationCore.ts";
import type { DurableEvent, SessionView } from "../src/types.ts";
import { flatSource } from "./source.ts";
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
const { SessionPanel } = await vite.ssrLoadModule("/src/Sidebar.tsx");
const { SETTINGS_SECTIONS, isAdvancedSection } = await vite.ssrLoadModule("/src/settings/SettingsNav.tsx");

const session = (
  events: DurableEvent[],
  messages: unknown[] = [{ message_id: "u1", role: "user", text: "检查", created_at_ms: 1 }],
) =>
  ({
    id: "s1",
    session_id: "s1",
    title: "t",
    created_at_ms: 1,
    updated_at_ms: 2,
    running: false,
    liveBlocks: {},
    events,
    messages,
  }) as unknown as SessionView;

// ---- 1. 工具时间线 / Tool timeline
test("tool timeline: one mark per step, overflow counted, total time includes running steps", () => {
  assert.equal(timelineMark({ state: "running" }), "running");
  assert.equal(timelineMark({ state: "failed" }), "failed");
  assert.equal(timelineMark({ state: "failed", final: {} }), "done");
  assert.equal(timelineMark({ state: "cancelled" }), "stopped");
  assert.equal(timelineMark({ state: "completed" }), "done");
  const tools = [
    ...Array.from({ length: 14 }, () => ({ state: "completed", duration_ms: 100 })),
    { state: "failed", duration_ms: 50 },
    { state: "running", started_at_ms: 1_000 },
  ];
  const tl = groupTimeline(tools, 3_000, 12);
  assert.equal(tl.marks.length, 12);
  assert.equal(tl.more, 4);
  assert.deepEqual(tl.marks.slice(-2), ["failed", "running"]);
  assert.equal(tl.totalMs, 14 * 100 + 50 + 2_000);
});

test("tool timeline renders collapsed: summary carries the step marks and total, the group stays closed", () => {
  const events = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "tool.state", { call_id: "c1", name: "read", state: "completed", rationale: "读 A", duration_ms: 1200 }),
    ev(4, "tool.state", {
      call_id: "c2",
      name: "grep",
      state: "failed",
      rationale: "搜 B",
      duration_ms: 300,
      error: "boom",
    }),
    ev(5, "tool.state", { call_id: "c3", name: "bash", state: "completed", rationale: "跑测试", duration_ms: 500 }),
    ev(6, "message.part", { message_id: "m1", kind: "text", text: "好了。" }),
    ev(7, "run.finished", { status: "completed" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: session(events) }));
  const group = html.match(/<details class="fold act flow-group[^"]*"[^>]*>/)?.[0] ?? "";
  assert.ok(group, "group rendered");
  assert.doesNotMatch(group, /\sopen/, "a settled group is collapsed by default");
  const summary = html.slice(html.indexOf(group), html.indexOf("</summary>", html.indexOf(group)));
  assert.equal((summary.match(/class="tl-mark is-/g) ?? []).length, 3);
  assert.match(summary, /tl-mark is-failed/);
  assert.match(summary, /class="t tl-total"[^>]*>2\.0 s/);
  assert.match(summary, /3 步/);
});

// ---- 4. 窗口化渲染 / Windowed rendering
test("render window: tail stays mounted, placeholders reuse measured heights, scroll correction only above the viewport", () => {
  assert.equal(slotInitiallyMounted(100 - SLOT_INITIAL_TAIL, 100), true);
  assert.equal(slotInitiallyMounted(100 - SLOT_INITIAL_TAIL - 1, 100), false);
  assert.equal(slotPinned(100 - SLOT_KEEP_TAIL, 100, false), true);
  assert.equal(slotPinned(3, 100, false), false);
  assert.equal(slotPinned(3, 100, true), true, "the running turn never unmounts");
  const win = new SlotWindow();
  assert.equal(win.placeholder("a"), SLOT_ESTIMATE_PX);
  assert.equal(win.unmount("a", 400), 400, "an unmounted slot keeps its exact height");
  win.record("b", 200);
  assert.equal(win.placeholder("never-seen"), 300, "unmeasured items use the running average");
  // 占位 300 -> 实际 500：在视口上方要补 200，视口里不补 / 300 -> 500 above the viewport shifts by 200.
  assert.equal(win.mount("c", 500, -900, 0), 200);
  assert.equal(win.mount("d", 100, 50, 0), 0);
  assert.equal(win.mount("a", 400, -2000, 0), 0, "remounting at the measured height never jumps");
  // When actual DOM placeholder height differs from the drifted running average, mount() uses beforeHeight.
  assert.equal(win.mount("e", 600, -500, 0, 140), 460);
  assert.equal(slotScrollAdjust(-10, 0, 120, 80), -40);
  win.forget("c");
  assert.equal(win.measured("c"), false);
});

test("session find includes distant messages, joining parts at their actual slot instead of the final footer", async () => {
  const { loadedMessageRows } = await vite.ssrLoadModule("/src/Messages.tsx");
  const ids = Array.from({ length: 80 }, (_, i) => "u" + i);
  const messages = new Map(ids.map((slot) => [slot, { text: "问题 " + slot }]));
  messages.set("reply", { text: "远处回答" });
  const parts = [
    ev(2, "message.part", { message_id: "reply", text: "远处" }),
    ev(3, "message.part", { message_id: "reply", text: "回答" }),
  ];
  const rows = loadedMessageRows([...ids, "reply"], messages, new Set(["reply"]), new Map([["u0", parts]]), new Map());
  assert.equal(slotInitiallyMounted(0, ids.length), false);
  assert.deepEqual(rows.slice(0, 2), [
    { slot: "u0", text: "问题 u0" },
    { slot: "u0", part: "2", text: "远处回答" },
  ]);
  assert.equal(rows.length, 81);
});

test("render window: server rendering keeps every slot rendered (no placeholders)", () => {
  const events: DurableEvent[] = [];
  const messages: unknown[] = [];
  for (let i = 0; i < 60; i++) {
    messages.push({ message_id: "u" + i, role: "user", text: "问题 " + i, created_at_ms: i * 10 });
    messages.push({
      message_id: "a" + i,
      role: "assistant",
      text: "回答 " + i,
      created_at_ms: i * 10 + 1,
      run_id: "r" + i,
    });
  }
  const html = renderToString(() => ReplayTimeline({ session: session(events, messages) }));
  assert.equal((html.match(/class="msg-slot"/g) ?? []).length, 120);
  assert.doesNotMatch(html, /msg-slot-idle/);
  assert.match(html, /问题 0/);
  assert.match(html, /回答 59/);
});
test("warnings render inline in their turn instead of pinned above history", () => {
  const events: DurableEvent[] = [
    ev(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "第一问" }, ""),
    ev(2, "run.started", { input_ids: ["i1"] }, "r1"),
    ev(3, "run.finished", { status: "succeeded" }, "r1"),
    ev(4, "input.enqueued", { input_id: "i2", message_id: "u2", role: "user", text: "第二问" }, ""),
    ev(5, "run.started", { input_ids: ["i2"] }, "r2"),
    ev(
      6,
      "provider.warning",
      { code: "BACKEND_CONTEXT_RESET", message: "BACKEND_CONTEXT_RESET: 期望续接旧会话" },
      "r2",
    ),
    ev(7, "run.finished", { status: "succeeded" }, "r2"),
    ev(8, "context.bridge_auto_handoff_planned", { message: "将自动换窗；5 秒内发送消息可取消。" }, ""),
  ];
  const messages = [
    { message_id: "u1", role: "user", text: "第一问", created_at_ms: 100 },
    { message_id: "a1", role: "assistant", text: "第一答", created_at_ms: 200, run_id: "r1" },
    { message_id: "u2", role: "user", text: "第二问", created_at_ms: 300 },
    { message_id: "a2", role: "assistant", text: "第二答", created_at_ms: 400, run_id: "r2" },
  ];
  const html = renderToString(() => ReplayTimeline({ session: session(events, messages) }));
  const iQ1 = html.indexOf("第一问");
  const iA1 = html.indexOf("第一答");
  const iQ2 = html.indexOf("第二问");
  const iWarn = html.indexOf("BACKEND_CONTEXT_RESET: 期望续接旧会话");
  const iA2 = html.indexOf("第二答");
  const iUnscoped = html.indexOf("将自动换窗");
  assert.ok(iQ1 >= 0 && iA1 > iQ1 && iQ2 > iA1 && iA2 > iQ2);
  assert.ok(iWarn > iQ2 && iWarn < iA2, "turn-scoped warning should render inside turn 2, not above history");
  assert.ok(iUnscoped > iA2, "unscoped notice should render at bottom after messages, not above history");
  assert.equal((html.match(/class="inline-alert"/g) ?? []).length, 2);
});

test("failed turn notice renders inline once and skips duplicate when failure message exists", () => {
  const reason = "protocol error: HTTP 400 INVALID_ARGUMENT";
  const events: DurableEvent[] = [
    ev(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "提问" }, ""),
    ev(2, "run.started", { input_ids: ["i1"] }, "r1"),
    ev(3, "run.finished", { status: "failed", reason }, "r1"),
  ];
  const withFailureMsg = renderToString(() =>
    ReplayTimeline({
      session: session(events, [
        { message_id: "u1", role: "user", text: "提问", created_at_ms: 100 },
        {
          message_id: "a1",
          role: "assistant",
          text: "",
          status: "failed",
          failureReason: reason,
          created_at_ms: 200,
          run_id: "r1",
        },
      ]),
    }),
  );
  assert.equal((withFailureMsg.match(/class="inline-alert"/g) ?? []).length, 1);
  assert.doesNotMatch(withFailureMsg, /<summary>原始信息<\/summary>/);
  assert.ok(withFailureMsg.indexOf("提问") < withFailureMsg.indexOf(reason));

  const withoutFailureMsg = renderToString(() =>
    ReplayTimeline({
      session: session(events, [{ message_id: "u1", role: "user", text: "提问", created_at_ms: 100 }]),
    }),
  );
  assert.equal((withoutFailureMsg.match(/class="inline-alert"/g) ?? []).length, 1);
  assert.ok(withoutFailureMsg.indexOf("提问") < withoutFailureMsg.indexOf(reason));
});

test("non-terminal turn warnings render above turn-flow while terminal failures render below", () => {
  const events: DurableEvent[] = [
    ev(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "开始长任务" }, ""),
    ev(2, "run.started", { input_ids: ["i1"] }, "r1"),
    ev(3, "provider.warning", { code: "QUOTA_HIGH", message: "订阅额度提醒：5 小时额度已用 90%" }, "r1"),
    ev(4, "message.part", { message_id: "a1", kind: "text", text: "正在持续输出正文内容" }, "r1"),
    ev(5, "run.finished", { status: "failed", reason: "upstream timeout at end" }, "r1"),
  ];
  const html = renderToString(() =>
    ReplayTimeline({
      session: session(events, [{ message_id: "u1", role: "user", text: "开始长任务", created_at_ms: 100 }]),
    }),
  );
  const iWarn = html.indexOf("订阅额度提醒：5 小时额度已用 90%");
  const iFlow = html.indexOf("正在持续输出正文内容");
  const iFail = html.indexOf("upstream timeout at end");
  assert.ok(
    iWarn >= 0 && iFlow > iWarn,
    "non-terminal warning should stay above turn-flow instead of hanging at bottom",
  );
  assert.ok(iFail > iFlow, "terminal run failure should render after turn-flow");
});

// ---- 3. 返回键关弹层 / Back closes modals
function fakeHistory() {
  const entries: unknown[] = [{ minarPanel: { token: "p", stack: [{ kind: "ledger" }] } }];
  let index = 0;
  const listeners: ((state: unknown) => void)[] = [];
  const queue: (() => void)[] = [];
  return {
    entries,
    listeners,
    queue,
    get index() {
      return index;
    },
    port: {
      get state() {
        return entries[index];
      },
      pushState(data: unknown) {
        entries.splice(index + 1);
        entries.push(data);
        index++;
      },
      back() {
        queue.push(() => {
          if (index > 0) {
            index--;
            for (const l of listeners) l(entries[index]);
          }
        });
      },
    },
    flush() {
      while (queue.length) queue.shift()!();
    },
    userBack() {
      this.port.back();
      this.flush();
    },
  };
}

test("modal history: Back closes the top layer only, and a UI close pops its own entry", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  const closed: string[] = [];
  let releaseSheet = () => {};
  let releaseDialog = () => {};
  releaseSheet = mh.open(() => {
    closed.push("sheet");
    releaseSheet();
  });
  releaseDialog = mh.open(() => {
    closed.push("dialog");
    releaseDialog();
  });
  assert.equal(h.index, 2);
  assert.deepEqual(
    (h.port.state as Record<string, unknown>).minarPanel,
    { token: "p", stack: [{ kind: "ledger" }] },
    "panel snapshot survives the push",
  );
  h.userBack();
  assert.deepEqual(closed, ["dialog"]);
  assert.equal(mh.depth(), 1);
  assert.equal(deferred.length, 0, "a layer closed by Back does not go back again");
  // 界面里关掉：下一拍退掉自己的条目 / Closed from the UI: its own entry is popped on the next tick.
  releaseSheet();
  deferred.shift()!();
  h.flush();
  assert.equal(h.index, 0);
  assert.equal(modalSerial(h.port.state, "t"), 0);
});

test("modal history: a layer opened while the previous one still steps back stays open", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  mh.open(() => {})();
  for (const fn of deferred.splice(0)) fn();
  let closed = 0;
  const release = mh.open(() => {
    closed++;
    release();
  });
  // Only now does the browser finish the step back that the first layer asked for.
  h.flush();
  assert.equal(closed, 0);
  assert.equal(mh.depth(), 1);
  h.userBack();
  assert.equal(closed, 1);
  assert.equal(h.index, 0);
});

test("modal history: close-then-open in one tick leaves an orphan that Back skips; busy layers re-push", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  const releaseA = mh.open(() => {});
  releaseA();
  let releaseB = () => {};
  const closed: string[] = [];
  releaseB = mh.open(() => {
    closed.push("B");
    releaseB();
  });
  for (const fn of deferred.splice(0)) fn();
  h.flush();
  assert.equal(h.index, 2, "the stale entry under B is not popped while B is current");
  h.userBack();
  assert.deepEqual(closed, ["B"]);
  assert.equal(h.index, 0, "landing on the orphan skips it");
  let busy = true;
  const releaseC = mh.open(
    () => {
      throw new Error("busy layer must not close");
    },
    () => busy,
  );
  h.userBack();
  assert.equal(mh.depth(), 1);
  assert.equal(modalSerial(h.port.state, "t") > 0, true, "busy layer re-pushed its entry");
  busy = false;
  releaseC();
  assert.equal((h.port.state as Record<string, unknown>)[MODAL_STATE_KEY] !== undefined, true);
});

test("reloading with nested modals skips stale layers, retaining the underlying panel", () => {
  const h = fakeHistory();
  const previous = createModalHistory({ history: h.port, token: "before" });
  previous.open(() => {});
  previous.open(() => {});
  assert.equal(h.index, 2);
  const current = createModalHistory({ history: h.port, token: "after" });
  h.listeners.push((state) => current.popstate(state));
  h.flush();
  assert.equal(h.index, 0);
  assert.deepEqual(h.port.state, { minarPanel: { token: "p", stack: [{ kind: "ledger" }] } });
  let closed = 0;
  current.open(() => {
    closed++;
  });
  h.userBack();
  assert.equal(closed, 1);
  assert.equal(h.index, 0);
});

test("appearance preview does not persist; discard restores both saved choices", async (t) => {
  const prefs = await vite.ssrLoadModule("/src/prefs.ts");
  const dataset: Record<string, string> = {};
  const writes = new Map<string, string>();
  const saved = { theme: prefs.themePref(), accent: prefs.accentPref() };
  const draft = { theme: "light", accent: "indigo" };
  const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { setItem: writes.set.bind(writes) },
  });
  Object.assign(globalThis, { document: { documentElement: { dataset } } });
  t.after(() => {
    prefs.previewAppearance();
    prefs.setThemePref(saved.theme);
    prefs.setAccentPref(saved.accent);
    Reflect.deleteProperty(globalThis, "document");
    if (storage) Object.defineProperty(globalThis, "localStorage", storage);
    else Reflect.deleteProperty(globalThis, "localStorage");
  });
  prefs.previewAppearance(draft);
  assert.deepEqual(dataset, draft);
  assert.deepEqual({ theme: prefs.themePref(), accent: prefs.accentPref() }, saved);
  prefs.previewAppearance();
  assert.deepEqual(dataset, saved);
  assert.equal(writes.size, 0);
  prefs.previewAppearance(draft);
  prefs.setThemePref(draft.theme);
  prefs.setAccentPref(draft.accent);
  prefs.previewAppearance();
  assert.deepEqual(dataset, draft);
  assert.equal(writes.get("harness.theme"), draft.theme);
  assert.equal(writes.get("harness.accent"), draft.accent);
});

// ---- 5. 离线可读 / Offline browsing
test("offline sidebar stays usable: list and search render enabled, mutations are disabled", async () => {
  const { SidebarFrame } = await vite.ssrLoadModule("/src/App.tsx");
  const frame = (signedIn: boolean) =>
    renderToString(() =>
      SidebarFrame({ authSession: () => (signedIn ? {} : null), ready: () => false, children: "会话" }),
    );
  assert.doesNotMatch(frame(true), /<fieldset[^>]*disabled/);
  assert.match(frame(true), /data-offline/);
  assert.match(frame(false), /<fieldset[^>]*disabled/);
  const s = {
    session_id: "s1",
    title: "已加载的会话",
    archived: false,
    pendingPermissions: [],
    events: [],
    messages: [],
    lastActivityAtMs: 1,
  };
  const render = (offline: boolean) =>
    renderToString(() =>
      SessionPanel({
        parts: { active: [s], archived: [] },
        activeSessionId: "s1",
        nowMs: 10,
        creating: false,
        offline,
        createUnsupported: false,
        canManage: true,
        archivingId: null,
        deleting: false,
        filter: "active",
        onFilter() {},
        onCreate() {},
        onSelect() {},
        onArchive() {},
        onRename() {},
        onDelete() {},
      }),
    );
  const offline = render(true);
  assert.match(offline, /已加载的会话/);
  assert.match(offline, /<button[^>]*class="new-session"[^>]*disabled/);
  assert.match(offline, /title="连接已断开：已加载的会话仍可浏览/);
  assert.doesNotMatch(offline, /<input[^>]*data-session-search[^>]*disabled/);
  assert.doesNotMatch(render(false), /<button[^>]*class="new-session"[^>]*disabled/);
});

test("offline timeline: a session whose history never loaded explains instead of spinning", async () => {
  const { MessageList } = await vite.ssrLoadModule("/src/Messages.tsx");
  const render = (offline: boolean) =>
    renderToString(() =>
      MessageList({
        session: session([], []),
        live: [],
        loading: true,
        offline,
        noProvider: false,
        waiting: null,
        unsupported: () => false,
      }),
    );
  assert.match(render(false), /正在加载历史消息/);
  assert.match(render(true), /恢复连接后会自动加载/);
  assert.doesNotMatch(render(true), /正在加载历史消息/);
});

// ---- 截断 / Truncation
test("truncation is decided in one place and accepts the candidate field names", () => {
  assert.equal(runTruncationReason({ stop_reason: "max_tokens" }), "max_tokens");
  assert.equal(runTruncationReason({ finish_reason: "length" }), "length");
  assert.equal(runTruncationReason({ truncated: true }), "truncated");
  assert.equal(runTruncationReason({ stop_reason: "end_turn" }), null);
  assert.equal(runTruncationReason({ status: "completed" }), null);
  assert.deepEqual(
    turnTruncation([
      ev(1, "run.finished", { stop_reason: "end_turn" }, "r0"),
      ev(2, "run.finished", { finish_reason: "max_tokens" }, "r1"),
    ]),
    { runId: "r1", reason: "max_tokens" },
  );
  assert.equal(
    turnTruncation([
      ev(1, "run.finished", { finish_reason: "max_tokens" }, "r0"),
      ev(2, "run.finished", { status: "completed" }, "r1"),
    ]),
    null,
    "only the last finish counts",
  );
});

test("truncated last turn shows the Continue notice", () => {
  const events = [
    ev(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    ev(2, "run.started", { input_ids: ["i1"] }),
    ev(3, "message.part", { message_id: "m1", kind: "text", text: "写到一半" }),
    ev(4, "run.finished", { status: "completed", stop_reason: "max_tokens" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: session(events) }));
  assert.match(html, /class="turn-truncated"/);
  assert.match(html, /回答到达输出上限被截断/);
});

// ---- 子代理 / Subagents
test("subagent display state: finished-but-undelivered gets its own state; failures read from failure_reason", () => {
  assert.equal(subagentDisplayState({ state: "completed", result_pending: true }), "pending_delivery");
  assert.equal(subagentDisplayState({ state: "running", result_pending: true }), "running");
  assert.equal(subagentDisplayState({ state: "completed" }), "completed");
  assert.equal(
    subagentFailureText({ state: "failed", failure_reason: "模型超时（120 s）", error: "timeout" }),
    "模型超时（120 s）",
  );
  assert.equal(subagentFailureText({ state: "failed", error: "timeout" }), "timeout");
});

// ---- 设置分层与小项 / Settings tiers and small fixes
test("settings: the basic tier is exactly presets, models, providers, devices and appearance", () => {
  const basic = SETTINGS_SECTIONS.filter(([id]: [string]) => !isAdvancedSection(id)).map(([id]: [string]) => id);
  assert.deepEqual(basic, ["features", "tiers", "providers", "devices", "appearance"]);
  assert.deepEqual(
    SETTINGS_SECTIONS.filter(([id]: [string]) => isAdvancedSection(id)).map(([id]: [string]) => id),
    ["advanced", "decision", "mcp"],
  );
});

test("secondary text reaches 4.5:1 on every surface in both themes; composer text is 16px", () => {
  const css = flatSource("styles.css");
  const lum = (hex: string) => {
    const c = [1, 3, 5]
      .map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
      .map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
    return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
  };
  const ratio = (a: string, b: string) => {
    const x = lum(a),
      y = lum(b);
    return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
  };
  for (const selector of [':root, [data-theme="dark"] {', '[data-theme="light"] {']) {
    const block = css.slice(css.indexOf(selector), css.indexOf("}", css.indexOf(selector)));
    const v = (name: string) => block.match(new RegExp("--" + name + ":\\s*(#[0-9a-f]{6})"))![1];
    for (const fg of ["mute", "sub"])
      for (const bg of ["bg", "side", "surface", "sunken", "hover"]) {
        assert.ok(ratio(v(fg), v(bg)) >= 4.5, `${selector} --${fg} on --${bg}: ${ratio(v(fg), v(bg)).toFixed(2)}`);
      }
  }
  assert.match(css, /\.composer textarea \{[^}]*font: 16px/);
});

// ---- 没有会话也能先选附件 / Attachments before the first session exists
test("attachments picked before a session exist are staged locally and uploaded once the first send creates one", async () => {
  const { createAttachmentDrafts } = await vite.ssrLoadModule("/src/AttachmentPicker.tsx");
  const opened: string[] = [];
  class FakeXhr {
    status = 200;
    responseText = "";
    withCredentials = false;
    upload: { onprogress?: unknown } = {};
    onload?: () => void;
    onerror?: () => void;
    onabort?: () => void;
    url = "";
    open(_method: string, url: string) {
      this.url = url;
      opened.push(url);
    }
    setRequestHeader() {}
    abort() {}
    send(file: File) {
      this.responseText = JSON.stringify({
        id: "att-" + file.name,
        session_id: "s-new",
        name: file.name,
        blob: { blake3: "x", bytes: 1, media_type: "text/plain" },
      });
      queueMicrotask(() => this.onload?.());
    }
  }
  const original = (globalThis as Record<string, unknown>).XMLHttpRequest;
  (globalThis as Record<string, unknown>).XMLHttpRequest = FakeXhr;
  try {
    let sid: string | undefined;
    const notices: string[] = [];
    const drafts = createAttachmentDrafts(
      () => sid,
      () => "csrf",
      (n: string) => notices.push(n),
    );
    drafts.add([new File(["a"], "plan.txt", { type: "text/plain" })]);
    assert.deepEqual(notices, [], "no longer asks to create a session first");
    assert.equal(drafts.items().length, 1);
    assert.equal(drafts.items()[0].status, "staged");
    assert.equal(drafts.ready(), true, "staged files do not block the first send");
    assert.equal(opened.length, 0, "nothing uploads without a session");
    sid = "s-new";
    const ids = await drafts.adopt("s-new");
    assert.deepEqual(ids, ["att-plan.txt"]);
    assert.equal(opened.length, 1);
    assert.match(opened[0], /\/api\/sessions\/s-new\/attachments\/upload\/plan\.txt$/);
    assert.equal(drafts.items()[0].status, "ready");
  } finally {
    (globalThis as Record<string, unknown>).XMLHttpRequest = original;
  }
});
