import assert from "node:assert/strict";
import { test } from "node:test";
import { explainError } from "../../src/lib/errors.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { backendNotices, createInitialState, NOTICE_LIMIT, runPhaseLabel } from "../../src/state/selectors.ts";
import { event } from "../helpers/events.ts";

const ev = (seq: string, type: string, data: Record<string, unknown>, run_id = "run-2") =>
  event(seq, type, data, { run_id });

test("自检失败的降级说明在线与回放可见", () => {
  const events = [
    ev("1", "provider.warning", { code: "REWIND_UNAVAILABLE_DEGRADED", message: "闪回自检未通过，仍可正常对话" }),
    ev("2", "provider.warning", { code: "TAIL_STRIP_UNAVAILABLE_DEGRADED", message: "保留原转写" }),
  ];
  assert.deepEqual(backendNotices(events), ["闪回自检未通过，仍可正常对话", "保留原转写"]);
});

test("quota warning remains visible as its actionable Chinese message", () => {
  const message = "订阅额度提醒：5 小时额度已用 90.0%，已安排收尾，重置后将自动唤醒。";
  const events = [ev("1", "provider.warning", { code: "QUOTA_HIGH", message })];
  assert.deepEqual(backendNotices(events).map(explainError), [message]);
});

test("正常 AGY 流程提示不进告警条 / normal AGY info is not a warning banner", () => {
  const events = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", { code: "AGY_HANDOFF_REBUILD", message: "AGY 不支持闪回" }),
    ev("3", "provider.warning", { code: "AGY_STARTING", message: "AGY 回合已提交" }),
    ev("4", "provider.warning", { code: "AGY_QUOTA_LOW", message: "quota low" }),
  ];
  assert.deepEqual(backendNotices(events), ["quota low"]);
});

test("AGY 启动阶段并入状态行，输出开始或回合结束后消失 / phase label clears on output or run end", () => {
  const started = [ev("1", "run.started", {}), ev("2", "provider.warning", { code: "AGY_STARTING" })];
  assert.match(runPhaseLabel(started, "run-2") ?? "", /AGY 启动中/);
  assert.equal(runPhaseLabel(started, null), null);
  assert.equal(
    runPhaseLabel([...started, ev("3", "message.finalized", { message_id: "m", role: "assistant" })], "run-2"),
    null,
  );
  assert.match(
    runPhaseLabel([...started, ev("3", "message.finalized", { message_id: "u", role: "user" })], "run-2") ?? "",
    /AGY 启动中/,
  );
  assert.equal(runPhaseLabel(started, "run-3"), null);
});

test("回退恢复提示不长挂在回合底部告警条，并入状态行并在输出开始后消失 / REWIND_RECOVERED is normal flow, not a persistent inline alert", () => {
  const coded = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "REWIND_RECOVERED",
      message:
        "已用 Squash 上下文新开 Claude 会话 / Rebuilt Claude conversation with Squash context: no deliverable sealed native checkpoint",
    }),
  ];
  const uncoded = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", { message: "[REWIND_RECOVERED] Rebuilt Claude conversation with Squash context" }),
  ];
  assert.deepEqual(backendNotices(coded), []);
  assert.deepEqual(backendNotices(uncoded), []);
  assert.match(runPhaseLabel(coded, "run-2") ?? "", /已用回退上下文重建会话/);
  assert.match(runPhaseLabel(uncoded, "run-2") ?? "", /已用回退上下文重建会话/);
  assert.equal(runPhaseLabel(coded, "run-2", true), null);
  assert.equal(runPhaseLabel([...coded, ev("3", "message.part", { kind: "reasoning", text: "ok" })], "run-2"), null);
  assert.equal(runPhaseLabel(coded, null), null);
});

test("切换模型重建会话提示不长挂底部告警条，并入状态行并在输出开始后消失 / MODEL_SWITCH_CONTEXT_REBUILT is normal flow", () => {
  const switched = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "MODEL_SWITCH_CONTEXT_REBUILT",
      message:
        "切换模型：已使用公开正文重建独立原生会话，不转交前一模型的 thinking / Model switched with public text only",
    }),
  ];
  assert.deepEqual(backendNotices(switched), []);
  assert.match(runPhaseLabel(switched, "run-2") ?? "", /已切换模型并重建会话/);
  assert.equal(runPhaseLabel(switched, "run-2", true), null);
  assert.equal(runPhaseLabel([...switched, ev("3", "message.part", { kind: "reasoning", text: "ok" })], "run-2"), null);
  assert.equal(runPhaseLabel(switched, null), null);
});

test("正常换窗重建上下文、路由切换、跳过自动挤压不进底部告警条；意外会话重置仍保留告警 / normal rebuilds are phase-only while unexpected context resets still warn", () => {
  const normal = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "BACKEND_CONTEXT_RESET",
      message: "闪回不可用或抽骨换窗：新建 Claude 会话并带上下文前缀 / New Claude conversation with context prefix",
    }),
    ev("3", "provider.warning", {
      code: "AGY_ROUTE_SWITCH",
      message: "AGY 路由切换（原生→网关）：切换前的工具与思考历史已转为普通文本上下文 / Switched to AGY gateway",
    }),
    ev("4", "provider.warning", {
      code: "REWIND_SQUASH_SKIPPED",
      message: "自动挤压未执行 / Automatic squash skipped: invalid argument: UNSAFE_REWIND_ANCHOR",
    }),
  ];
  assert.deepEqual(backendNotices(normal), []);
  assert.match(runPhaseLabel(normal.slice(0, 2), "run-2") ?? "", /已新建会话并带上下文前缀/);
  assert.match(runPhaseLabel(normal.slice(0, 3), "run-2") ?? "", /已切换 AGY 路由/);
  assert.equal(runPhaseLabel(normal.slice(0, 2), "run-2", true), null);
  assert.equal(
    runPhaseLabel([...normal.slice(0, 2), ev("5", "tool.state", { call_id: "c1", state: "running" })], "run-2"),
    null,
  );

  const unexpected = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "BACKEND_CONTEXT_RESET",
      message: "BACKEND_CONTEXT_RESET: 期望续接旧会话",
    }),
  ];
  assert.deepEqual(backendNotices(unexpected), ["BACKEND_CONTEXT_RESET: 期望续接旧会话"]);
});

test("未知错误显示具体原因而非通用文案 / unknown errors show the concrete reason", () => {
  assert.equal(explainError("upstream said: model overloaded\nstack..."), "upstream said: model overloaded");
  assert.match(explainError(""), /请检查供应商状态/);
});

test("the same notice is shown once", () => {
  let state = createInitialState();
  for (let i = 0; i < 20; i++) state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  state = reduceState(state, { type: "notice.push", message: "other" });
  assert.deepEqual(state.notices, ["WebSocket closed", "other"]);
  state = reduceState(state, { type: "notice.clear", index: 0 });
  state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  assert.deepEqual(state.notices, ["other", "WebSocket closed"]);
});

test("warnings from the log appear once and stay few on replay", () => {
  const warn = (id: number, message: string) => event(id, "provider.warning", { message });
  assert.deepEqual(backendNotices([warn(1, "same"), warn(2, "same")]), ["same"]);
  assert.deepEqual(backendNotices(Array.from({ length: 10 }, (_, i) => warn(i, String(i)))), ["5", "6", "7", "8", "9"]);
});

test("every way to a notice drops repeats and keeps the latest few", () => {
  let s = createInitialState();
  for (let i = 0; i < NOTICE_LIMIT * 2; i++) s = reduceState(s, { type: "notice.push", message: String(i) });
  for (let i = 0; i < 2; i++) {
    s = reduceState(s, { type: "permission.expired", permissionId: "expired" });
    s = reduceState(s, { type: "capability.unsupported", method: "unknown", message: "不可用" });
  }
  assert.equal(s.notices.length, NOTICE_LIMIT);
  assert.deepEqual(s.notices.slice(-2), ["这个审批已失效", "不可用"]);
  assert.ok(!s.notices.includes("0"));
});

test("an unsupported quota stays silent, another unsupported command is told", () => {
  const initial = createInitialState();
  const next = reduceState(initial, { type: "capability.unsupported", method: "usage.get" });
  assert.deepEqual(next.notices, initial.notices);
  assert.equal(next.connection.unsupportedMethods["usage.get"], true);
  const other = reduceState(initial, { type: "capability.unsupported", method: "turn.send" });
  assert.equal(other.notices.length, initial.notices.length + 1);
  const unknown = reduceState(initial, {
    type: "usage.updated",
    quotaBuckets: [{ quota_bucket_id: "agy:gemini", provider_id: "agy", label: "AGY", windows: [] }],
    cacheTtlRemainingMs: null,
    observedAtMs: 1,
  });
  assert.deepEqual(unknown.notices, initial.notices);
  assert.deepEqual(unknown.quotaBuckets["agy:gemini"].windows, []);
});

test("advice for the model is no warning for the user", () => {
  const events = ["hint", "urge", "force"].map((level, i) => ({
    event_id: String(i),
    stream_id: "session",
    seq: String(i + 1),
    gseq: String(i + 1),
    type: "context.handoff_advised",
    event_version: 1,
    at_ms: i,
    data: {
      level,
      source: "claude_sdk",
      message: "handoff " + level,
      current_usage_tokens: 503752,
      effective_limit: 256000,
    },
  }));
  assert.deepEqual(backendNotices(events), []);
  const runtime = events.map((e) => ({ ...e, data: { ...e.data, source: undefined } }));
  assert.deepEqual(backendNotices(runtime), ["handoff hint", "handoff urge", "handoff force"]);
});
