import { t } from "../../i18n/translate.ts";
import type { RevertReply } from "../../rpc/wire.ts";
import type { DurableEvent, RevertMode } from "../../types.ts";

/** An unsent context-only revert can be undone; mirrors the server check and only drives the entry point. */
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

/**
 * What a revert actually did. A successful RPC is not a finished revert: externally modified files are
 * skipped (the context still reverts), and an I/O error stops the restore and leaves the context.
 */
export function revertOutcome(
  mode: RevertMode,
  reply: RevertReply | null | undefined,
): { complete: boolean; contextReverted: boolean; message: string } {
  const label = {
      context_only: t("Conversation only"),
      files_only: t("Files only"),
      both: t("Conversation and files"),
    }[mode],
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
      message: t(
        "Going back stopped at an error while files were restored ({error}). Files restored: {restored}, not handled: {left}{context}.",
        {
          error: ioError,
          restored,
          left: unrestored.length,
          context: touchesContext ? t("; the conversation did not go back") : "",
        },
      ),
    };
  if (conflicts.length) {
    const names =
      conflicts
        .slice(0, 3)
        .map((c) => c.path_display || t("unknown path"))
        .join(t(", ")) + (conflicts.length > 3 ? t(" and others") : "");
    return {
      complete: false,
      contextReverted: touchesContext,
      message: t(
        "Went back only in part. Files that were changed elsewhere since then and are not overwritten: {changed} ({names}); files restored: {restored}{left}{context}.",
        {
          changed: conflicts.length,
          names,
          restored,
          left: unrestored.length ? t(", not handled: {left}", { left: unrestored.length }) : "",
          context: touchesContext ? t("; the conversation went back") : "",
        },
      ),
    };
  }
  if (report && (unrestored.length || report.all_restored === false))
    return {
      complete: false,
      contextReverted: touchesContext,
      message: t("Went back only in part. Files restored: {restored}, not handled: {left}{context}.", {
        restored,
        left: unrestored.length,
        context: touchesContext ? t("; the conversation went back") : "",
      }),
    };
  if (reply?.rejection)
    return {
      complete: false,
      contextReverted: false,
      message: t("Going back was refused: {reason}", {
        reason: reply.rejection.reason ?? reply.rejection.message ?? t("the server gave no reason"),
      }),
    };
  return {
    complete: true,
    contextReverted: touchesContext,
    message: t("Went back: {what}{files}", {
      what: label,
      files: report ? t(", files restored: {restored}", { restored }) : "",
    }),
  };
}
