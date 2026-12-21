import test from "node:test";
import assert from "node:assert/strict";
import { backendNotices, runPhaseLabel } from "../src/stateCore.ts";
import { explainError } from "../src/providerCore.ts";

const ev = (seq: string, type: string, data: Record<string, unknown>, run_id = "run-2") =>
  ({ session_id: "s", seq, gseq: seq, type, run_id, at_ms: Number(seq), data }) as any;

test("自检失败的降级说明在线与回放可见",()=>{const events=[ev("1","provider.warning",{code:"REWIND_UNAVAILABLE_DEGRADED",message:"闪回自检未通过，仍可正常对话"}),ev("2","provider.warning",{code:"TAIL_STRIP_UNAVAILABLE_DEGRADED",message:"保留原转写"})];assert.deepEqual(backendNotices(events),["闪回自检未通过，仍可正常对话","保留原转写"]);});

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
  assert.equal(runPhaseLabel([...started, ev("3", "message.started", { message_id: "m", role: "assistant" })], "run-2"), null);
  assert.match(runPhaseLabel([...started, ev("3", "message.started", { message_id: "u", role: "user" })], "run-2") ?? "", /AGY 启动中/);
  assert.equal(runPhaseLabel(started, "run-3"), null);
});

test("回退恢复提示不长挂在回合底部告警条，并入状态行并在输出开始后消失 / REWIND_RECOVERED is normal flow, not a persistent inline alert", () => {
  const coded = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", { code: "REWIND_RECOVERED", message: "已用 Squash 上下文新开 Claude 会话 / Rebuilt Claude conversation with Squash context: no deliverable sealed native checkpoint" }),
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
      message: "切换模型：已使用公开正文重建独立原生会话，不转交前一模型的 thinking / Model switched with public text only",
    }),
  ];
  assert.deepEqual(backendNotices(switched), []);
  assert.match(runPhaseLabel(switched, "run-2") ?? "", /已切换模型并重建会话/);
  assert.equal(runPhaseLabel(switched, "run-2", true), null);
  assert.equal(runPhaseLabel([...switched, ev("3", "message.part", { kind: "reasoning", text: "ok" })], "run-2"), null);
  assert.equal(runPhaseLabel(switched, null), null);
});

test("未知错误显示具体原因而非通用文案 / unknown errors show the concrete reason", () => {
  assert.equal(explainError("upstream said: model overloaded\nstack..."), "upstream said: model overloaded");
  assert.match(explainError(""), /请检查供应商状态/);
});
