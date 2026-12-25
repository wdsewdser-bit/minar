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
 * The results in the events of a session that matter to someone who is away:
 * - a turn is done (run.finished, not cancelled)
 * - a turn failed or was cut off (run.finished with failed, uncertain or error, or by a restart or a crash), unless
 *   the session tries it again without the user
 * - a permission is asked for (permission.requested)
 * - a quota is nearly used up (provider.warning with the code QUOTA_HIGH)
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
    if (typeof event.data?.retry_at_ms === "number") return null;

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

/** Whether an event counts as unread and whether it becomes a desktop notification while the page is hidden. */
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

/** The next number of unread results on the browser tab; 0 while the page is visible. */
export function nextUnreadCount(
  current: number,
  input: { hidden: boolean; decision: AwayEventDecision | null },
): number {
  if (!input.hidden) return 0;
  const base = Math.max(0, Math.floor(current));
  return input.decision?.countUnread ? base + 1 : base;
}

/** The title of the browser tab with the number of unread results, such as "(2) Harness". */
export function formatDocumentTitle(baseTitle: string, unreadCount: number): string {
  const cleanBase = baseTitle.replace(/^\(\d+\)\s+/, "").trim() || "Minar";
  const count = Math.max(0, Math.floor(unreadCount));
  return count > 0 ? `(${count}) ${cleanBase}` : cleanBase;
}
