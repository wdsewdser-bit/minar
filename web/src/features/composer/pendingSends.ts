import type { DurableEvent } from "../../types.ts";

/** 按会话管理在途发送计数：同一会话阻止重复提交，切到其他会话不阻塞 / Per-session in-flight send slots. */
export function isSendSlotActive(slots: Readonly<Record<string, number>>, sessionId?: string): boolean {
  return (slots[sessionId ?? ""] ?? 0) > 0;
}

export function acquireSendSlot(slots: Readonly<Record<string, number>>, sessionId?: string): Record<string, number> {
  const key = sessionId ?? "";
  return { ...slots, [key]: (slots[key] ?? 0) + 1 };
}

export function releaseSendSlot(slots: Readonly<Record<string, number>>, sessionId?: string): Record<string, number> {
  const key = sessionId ?? "";
  const count = (slots[key] ?? 0) - 1;
  const next = { ...slots };
  if (count > 0) next[key] = count;
  else delete next[key];
  return next;
}

export interface ReconcilablePendingSend {
  deviceId: string;
  commandId: string;
}

/** 用事件中的持久 (device_id, command_id) 与待确认发送对账，命中则返回可确认项，绝不猜正文 / Reconcile pending sends by durable (device_id, command_id). */
export function reconcilePendingSends<T extends ReconcilablePendingSend>(
  pending: Map<string, T>,
  events: readonly DurableEvent[],
): { remaining: Map<string, T>; confirmed: Array<{ sessionId: string; entry: T }> } {
  if (pending.size === 0 || events.length === 0) {
    return { remaining: pending, confirmed: [] };
  }
  let remaining = pending;
  const confirmed: Array<{ sessionId: string; entry: T }> = [];
  for (const event of events) {
    if (event.type !== "input.enqueued") continue;
    const sessionId = event.stream_id;
    if (!sessionId) continue;
    const entry = remaining.get(sessionId);
    if (!entry) continue;
    const deviceId = typeof event.data.device_id === "string" ? event.data.device_id : undefined;
    const commandId = typeof event.data.command_id === "string" ? event.data.command_id : undefined;
    if (!deviceId || !commandId) continue;
    if (entry.deviceId === deviceId && entry.commandId === commandId) {
      if (remaining === pending) remaining = new Map(pending);
      remaining.delete(sessionId);
      confirmed.push({ sessionId, entry });
    }
  }
  return { remaining, confirmed };
}
