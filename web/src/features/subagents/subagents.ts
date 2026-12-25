import type { SubagentItem } from "../../types.ts";

/** Display state; a finished child whose result is still queued gets its own state. */
export function subagentDisplayState(
  item: { state: string; result_pending?: boolean } | undefined,
  fallback = "running",
): string {
  const state = item?.state ?? fallback;
  return item?.result_pending === true && state === "completed" ? "pending_delivery" : state;
}

/** Why it failed, for a reader: the prepared failure_reason of the server, else the raw error. */
export function subagentFailureText(
  item: { state?: string; failure_reason?: string | null; error?: string } | undefined,
): string | undefined {
  if (!item) return undefined;
  const reason =
    typeof item.failure_reason === "string" && item.failure_reason.trim() ? item.failure_reason.trim() : undefined;
  const error = typeof item.error === "string" && item.error.trim() ? item.error.trim() : undefined;
  return reason ?? error;
}

/** What the deliver button says while no delivery RPC exists. */
export const DELIVER_AFTER_TURN_HINT = "结果会在主会话结束当前回合后送达；想马上用到，可以停止或结束当前回合。";

/** One source for the list header and the badge. */
export function splitSubagents(items: readonly SubagentItem[]): { running: SubagentItem[]; finished: SubagentItem[] } {
  const running: SubagentItem[] = [];
  const finished: SubagentItem[] = [];
  for (const item of items) (item.state === "running" ? running : finished).push(item);
  return { running, finished };
}

export const subagentKey = (item: SubagentItem) => item.child_id || item.call_id || "";

export const modelText = (item: SubagentItem) =>
  [item.tier, item.actual_model ?? item.model].filter(Boolean).join(" · ");

export const triggerTag = (item: SubagentItem) =>
  item.automatic ? (item.trigger === "prefetch" ? "预取" : "防滑坡") : "";

export const residentPhaseLabel = {
  running: "运行中",
  standby: "待命",
  quota_paused: "额度暂停",
  released: "已释放",
} as const;
