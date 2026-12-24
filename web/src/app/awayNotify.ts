import { wasInterrupted } from "../state/selectors.ts";
import type { DurableEvent } from "../types.ts";

export type AwayEventKind = "completed" | "failed" | "permission" | "quota";

export type NotifyPermissionState = NotificationPermission | "unsupported";

export interface AwayEventDecision {
  sessionId: string;
  kind: AwayEventKind;
  countUnread: boolean;
  shouldNotify: boolean;
  title: string;
  body: string;
}

export interface AwayEvaluateInput {
  event: DurableEvent;
  hidden: boolean;
  notifyEnabled: boolean;
  permission: NotifyPermissionState;
  sessionTitle?: string | null;
}

function truncateText(text: string, maxLen: number): string {
  const clean = text.replace(/\s+/g, " ").trim();
  if (clean.length <= maxLen) return clean;
  return `${clean.slice(0, maxLen - 1)}…`;
}

/**
 * 从会话事件流识别“离开模式”需要关注的结果事件：
 * - 回合完成（run.finished 且非 cancelled）
 * - 回合出错/中断（run.finished 且 status 为 failed/uncertain/error，或被服务重启、会话异常退出打断）
 * - 需要用户确认权限（permission.requested）
 * - 订阅额度快用完（provider.warning 且 code 为 QUOTA_HIGH）
 */
export function classifyAwayEvent(
  event: DurableEvent,
): { kind: AwayEventKind; sessionId: string; body: string } | null {
  const sessionId = event.stream_id;
  if (!sessionId || sessionId === "global") return null;

  if (event.type === "run.finished") {
    const status = String(event.data?.status ?? "");
    const reason = typeof event.data?.reason === "string" ? event.data.reason.trim() : "";
    const interrupted = wasInterrupted(reason);
    if (status === "cancelled" && !interrupted) return null;

    if (status === "failed" || status === "uncertain" || status === "error" || interrupted) {
      const detail = reason && reason !== status && reason !== "failed" ? `：${truncateText(reason, 60)}` : "";
      const body = status === "uncertain" && !detail ? "回合状态未知，请查看详情" : `回合出错${detail}`;
      return { kind: "failed", sessionId, body };
    }

    return {
      kind: "completed",
      sessionId,
      body: "回合已完成，点击查看结果",
    };
  }

  if (event.type === "permission.requested") {
    const action =
      typeof event.data?.action === "string" && event.data.action.trim() ? event.data.action.trim() : "操作";
    return {
      kind: "permission",
      sessionId,
      body: `需要确认权限：${truncateText(action, 48)}`,
    };
  }

  if (event.type === "provider.warning" && event.data?.code === "QUOTA_HIGH") {
    return { kind: "quota", sessionId, body: truncateText(String(event.data.message ?? "订阅额度快用完了"), 80) };
  }

  return null;
}

/**
 * 纯函数：判断页面隐藏期间是否应计入未读计数、是否应发送浏览器桌面通知。
 */
export function evaluateAwayNotification(input: AwayEvaluateInput): AwayEventDecision | null {
  const classified = classifyAwayEvent(input.event);
  if (!classified) return null;

  const countUnread = input.hidden;
  const shouldNotify = input.hidden && input.notifyEnabled && input.permission === "granted";
  const title = input.sessionTitle?.trim() || "Minar 会话";

  return {
    sessionId: classified.sessionId,
    kind: classified.kind,
    countUnread,
    shouldNotify,
    title,
    body: classified.body,
  };
}

/**
 * 纯函数：计算下一个标签页未读完成事件计数；页面可见时清零。
 */
export function nextUnreadCount(
  current: number,
  input: { hidden: boolean; decision: AwayEventDecision | null },
): number {
  if (!input.hidden) return 0;
  const base = Math.max(0, Math.floor(current));
  return input.decision?.countUnread ? base + 1 : base;
}

/**
 * 纯函数：格式化带未读计数的标签页标题，如 "(2) Harness"。
 */
export function formatDocumentTitle(baseTitle: string, unreadCount: number): string {
  const cleanBase = baseTitle.replace(/^\(\d+\)\s+/, "").trim() || "Minar";
  const count = Math.max(0, Math.floor(unreadCount));
  return count > 0 ? `(${count}) ${cleanBase}` : cleanBase;
}
