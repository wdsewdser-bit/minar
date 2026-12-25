import type { Tier } from "../types.ts";

/** How tool calls, jobs, daemons and subagents say what they are doing. */
const STATE_LABELS: Record<string, string> = {
  pending: "等待中",
  queued: "排队中",
  running: "运行中",
  completed: "完成",
  succeeded: "完成",
  failed: "失败",
  skipped: "已跳过",
  cancelled: "已取消",
  stopped: "已停止",
  interrupted: "已中断",
  timed_out: "已超时",
  uncertain: "结果未确认",
  quota_ended: "额度耗尽",
  // Only subagents report the last four.
  paused: "被中断（未完成）",
  pending_delivery: "结果待送达",
  not_running: "没有在运行",
  waiting: "等待回复",
};

/** A state that this version does not know is shown as the server wrote it. */
export const stateLabel = (state: string): string => STATE_LABELS[state] ?? state;

/** What became of a message to a subagent at work. */
const MESSAGE_LABELS: Record<string, string> = { delivered: "已送达", ended: "未读到", failed: "未送达" };

export const messageLabel = (state: string): string => MESSAGE_LABELS[state] ?? stateLabel(state);

/** The dot in front of a step. */
export type StateMark = "running" | "failed" | "stopped" | "done";

const STOPPED = new Set([
  "skipped",
  "cancelled",
  "stopped",
  "interrupted",
  "uncertain",
  "quota_ended",
  "paused",
  "waiting",
]);

export function stateMark(state: string): StateMark {
  if (state === "running" || state === "failed") return state;
  return STOPPED.has(state) ? "stopped" : "done";
}

export const TIER_LABELS: Record<Tier, string> = {
  low: "轻量 (low)",
  med: "主力 (med)",
  high: "旗舰 (high)",
  xhigh: "极限 (xhigh)",
};

const ROLE_LABELS: Record<string, string> = { user: "你", assistant: "助手", system: "系统", tool: "工具" };

export const roleLabel = (role: string | undefined) => ROLE_LABELS[role ?? "assistant"] ?? role ?? "助手";

export const CONNECTION_LABELS: Record<string, string> = {
  connected: "已连接",
  connecting: "正在连接",
  disconnected: "已断开",
  reconnecting: "正在重连",
  error: "连接出错",
  idle: "未连接",
};

export const connectionLabel = (status: string) => CONNECTION_LABELS[status] ?? status;
