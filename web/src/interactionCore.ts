import type { DurableEvent, RevertMode } from "./types.ts";
/**
 * 最新一次上下文回退之后还没发消息时可撤销；与服务端判定一致，只用于决定是否显示入口
 * An unsent context-only revert can be undone; mirrors the server check and only drives the entry point.
 */
export function undoableRevert(events: DurableEvent[]): boolean {
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    if (event.type === "input.enqueued" || event.type === "run.started") return false;
    if (event.type !== "context.activated") continue;
    const op = event.operation_id;
    return (
      event.data.reason === "revert" &&
      !!op &&
      !op.startsWith("undo:") &&
      !events.some((e) => e.operation_id === op && e.type === "file.change")
    );
  }
  return false;
}
/** 回退必须说明影响并明确确认 / Explain effects and require explicit confirmation before reverting. */
export function revertPrompt(mode: RevertMode, checkpoint: string): string {
  const effects = {
    context_only: "只回退对话上下文，不修改文件",
    files_only: "只恢复文件，不回退对话",
    both: "同时回退对话和文件",
  };
  return effects[mode] + "。目标：" + checkpoint + "。确认继续？";
}
export async function confirmedRevert(
  mode: RevertMode,
  checkpoint: string,
  confirm: (message: string) => boolean,
  apply: () => Promise<void>,
): Promise<boolean> {
  if (!confirm(revertPrompt(mode, checkpoint))) return false;
  await apply();
  return true;
}
/** 多次入口共用一个请求，避免首次请求与 bootstrap 争用 / Share one request across clicks/bootstrap. */
export function singleFlight<T>(action: () => Promise<T>): () => Promise<T> {
  let pending: Promise<T> | null = null;
  return () => {
    if (pending) return pending;
    pending = action().finally(() => {
      pending = null;
    });
    return pending;
  };
}
/** options 异步到达后重新应用受控值 / Reapply a controlled value after asynchronous options arrive. */
export function syncSelection(
  select: { value: string; options: ArrayLike<{ value: string; selected: boolean }> },
  value: string,
): void {
  for (const option of Array.from(select.options)) option.selected = option.value === value;
  select.value = value;
}
/** 旧 Cookie 探测不得覆盖较新的登录结果 / Stale cookie probes must not overwrite a newer login attempt. */
export class AuthGeneration {
  private version = 0;
  begin() {
    return ++this.version;
  }
  current() {
    return this.version;
  }
  isCurrent(version: number) {
    return version === this.version;
  }
}
/** Subscription delivery may lag a successful mutation acknowledgement. Never reuse an older CAS seq. */
export class SessionRevisions {
  private accepted = new Map<string, string>();
  next(id: string, observed: string) {
    const known = this.accepted.get(id) ?? "0";
    return BigInt(known) > BigInt(observed) ? known : observed;
  }
  acknowledge(id: string, seq: string) {
    this.accepted.set(id, this.next(id, seq));
  }
}
export function permissionReplyFeedback(decision: string) {
  return decision === "reject" ? "拒绝已提交" : "批准已提交；若再次出现，请核对新请求 ID 和文件内容";
}
export function requireCookie<T>(session: T | null): T {
  if (!session)
    throw new Error("配对凭据已提交，但登录 Cookie 未生效。请确认使用同一地址并允许本站 Cookie，再重新配对");
  return session;
}

export interface SessionChoiceOverride {
  target: import("./types.ts").TierBindingTarget;
  seq: string;
}

export function compareSeq(a: string | undefined, b: string | undefined): number {
  const ba = BigInt(a && /^\d+$/.test(a) ? a : "0");
  const bb = BigInt(b && /^\d+$/.test(b) ? b : "0");
  return ba < bb ? -1 : ba > bb ? 1 : 0;
}

export function isChoiceOverrideActive(
  override: SessionChoiceOverride | undefined,
  sessionLastSeq: string | undefined,
): override is SessionChoiceOverride {
  if (!override) return false;
  return compareSeq(sessionLastSeq, override.seq) < 0;
}

/**
 * 账本的自动读取：同一条连接上读失败过的会话不再自动重读，否则忙碌标志一复位就会再发一次，
 * 不停循环并刷出一串重复提示。换会话、重连或手动刷新后照常读取。
 * Automatic ledger load: a session whose read failed on this connection is not re-read on its own,
 * or the request would repeat forever with a stream of identical notices. Another session, a
 * reconnect or a manual refresh reads again.
 */
export function towerAutoLoad(input: {
  open: boolean;
  ready: boolean;
  sessionId?: string;
  loadedSessionId?: string;
  failed?: { sessionId: string; connection: unknown };
  connection: unknown;
}): boolean {
  if (!input.open || !input.ready || !input.sessionId || input.loadedSessionId === input.sessionId) return false;
  return !(input.failed && input.failed.sessionId === input.sessionId && input.failed.connection === input.connection);
}
/** session.revert 的回包里与文件恢复有关的部分 / The file-restore part of a session.revert reply. */
export interface RevertReply {
  file_report?: {
    restored_paths?: string[];
    conflicts?: Array<{ path_display?: string }>;
    unrestored_paths?: string[];
    partial_io_error?: string | null;
    all_restored?: boolean;
  } | null;
  rejection?: { reason?: string; message?: string } | null;
}
/**
 * 回退的实际结果。RPC 成功不等于回退完成：文件被别处改过时服务端跳过它们（上下文仍会回退），
 * 中途 I/O 出错时停下且不回退上下文。
 * What a revert actually did. A successful RPC is not a finished revert: externally modified files
 * are skipped (the context still reverts), and an I/O error stops the restore and leaves the context.
 */
export function revertOutcome(
  mode: RevertMode,
  reply: RevertReply | null | undefined,
): { complete: boolean; contextReverted: boolean; message: string } {
  const label = { context_only: "仅上下文", files_only: "仅文件", both: "上下文和文件" }[mode],
    touchesContext = mode !== "files_only";
  const report = reply?.file_report ?? undefined,
    conflicts = report?.conflicts ?? [],
    unrestored = report?.unrestored_paths ?? [],
    restored = report?.restored_paths?.length ?? 0,
    ioError = report?.partial_io_error || "";
  if (ioError)
    return {
      complete: false,
      contextReverted: false,
      message:
        "回退没有完成：恢复文件时出错后停止（" +
        ioError +
        "）。已恢复 " +
        restored +
        " 个文件，" +
        unrestored.length +
        " 个未处理" +
        (touchesContext ? "；对话上下文未回退" : "") +
        "。",
    };
  if (conflicts.length) {
    const names =
      conflicts
        .slice(0, 3)
        .map((c) => c.path_display || "未知路径")
        .join("、") + (conflicts.length > 3 ? " 等" : "");
    return {
      complete: false,
      contextReverted: touchesContext,
      message:
        "回退只完成了一部分：" +
        conflicts.length +
        " 个文件在那之后被别处改过，没有覆盖（" +
        names +
        "）；已恢复 " +
        restored +
        " 个文件" +
        (unrestored.length ? "，另有 " + unrestored.length + " 个未处理" : "") +
        (touchesContext ? "；对话上下文已回退" : "") +
        "。",
    };
  }
  if (report && (unrestored.length || report.all_restored === false))
    return {
      complete: false,
      contextReverted: touchesContext,
      message:
        "回退只完成了一部分：已恢复 " +
        restored +
        " 个文件，" +
        unrestored.length +
        " 个未处理" +
        (touchesContext ? "；对话上下文已回退" : "") +
        "。",
    };
  if (reply?.rejection)
    return {
      complete: false,
      contextReverted: false,
      message: "回退被拒绝：" + (reply.rejection.reason ?? reply.rejection.message ?? "服务端没有说明原因"),
    };
  return {
    complete: true,
    contextReverted: touchesContext,
    message: "回退已完成：" + label + (report ? "，已恢复 " + restored + " 个文件" : ""),
  };
}
/**
 * 复制一条消息。正文只加载了预览时先取全文；取到了但写剪贴板失败（等回包后浏览器不再认这次点击）
 * 就请用户再点一次，那时全文已在本地，复制是同步的。
 * Copy a message. A deferred body is loaded first; if the clipboard then refuses (the click is no
 * longer a user gesture after the round trip) ask for one more click, which copies synchronously.
 */
export async function copyMessageText(input: {
  deferred: () => boolean;
  text: () => string;
  loadFull: () => Promise<unknown> | void;
  write: (text: string) => Promise<boolean>;
}): Promise<string> {
  if (!input.deferred())
    return (await input.write(input.text())) ? "已复制到剪贴板" : "复制失败：浏览器未授予剪贴板权限";
  try {
    await input.loadFull();
  } catch {
    /* 按仍未加载处理 / Treated as still deferred below. */
  }
  if (input.deferred()) return "复制失败：完整正文没有读到，请稍后重试";
  return (await input.write(input.text())) ? "已复制完整正文到剪贴板" : "完整正文已加载，请再点一次“复制”";
}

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
