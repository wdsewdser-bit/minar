import type { DurableEvent, RevertMode } from "../../types.ts";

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
