import type { DurableEvent } from "../../types.ts";
import { INPUT_WITHDRAWN_LABEL } from "./withdrawInput.ts";

/** Where a message stands on its way into a run. It says nothing about who owns the reply, the tools or the usage. */
export type InputDelivery = {
  label: string;
  runId?: string;
  /** Set while the message can still be taken back. */
  cancelInputId?: string;
};

/** What a queued message waits for. The server takes it after the current batch of tools, not at the end of the run. */
function waiting(inputId: string, d: DurableEvent["data"]): InputDelivery | undefined {
  // A notice is an input too: while an earlier run goes on, it sits at the end of the timeline.
  if (d.role === "system_notification") return { label: "已排队 · 当前工具结束后处理" };
  if (d.requested_delivery === "steer") return { label: "插话 · 打断当前输出后送达，运行中的工具转入后台" };
  if (d.requested_delivery !== "queue") return undefined;
  return {
    label: "已排队 · 当前工具结束后送达",
    ...(d.cancelable_before_dispatch === true ? { cancelInputId: inputId } : {}),
  };
}

/** What became of a message; nothing to say when it arrived in the usual way. */
function outcome(e: DurableEvent): InputDelivery | undefined {
  if (e.type === "input.cancelled")
    return { label: e.data.reason === "user_cancelled_before_delivery" ? INPUT_WITHDRAWN_LABEL : "未投递" };
  if (e.type === "input.uncertain") return { label: "投递未确认 · 不会自动重发", runId: e.run_id };
  return e.data.effective_at === "next_step" ? { label: "已注入当前回合", runId: e.run_id } : undefined;
}

/** Brings the states by message id up to date. `messageIds` holds the message of each input. */
export function stepInputDelivery(
  states: Map<string, InputDelivery>,
  messageIds: ReadonlyMap<string, string>,
  e: DurableEvent,
): void {
  const d = e.data ?? {};
  const inputId = typeof d.input_id === "string" ? d.input_id : "";
  const messageId = messageIds.get(inputId) ?? (typeof d.message_id === "string" ? d.message_id : undefined);
  switch (e.type) {
    case "input.enqueued": {
      const state = inputId ? waiting(inputId, d) : undefined;
      if (state) states.set(String(d.message_id ?? inputId), state);
      break;
    }
    case "input.dispatching": {
      const id = messageIds.get(inputId);
      if (id && states.get(id)?.cancelInputId) states.set(id, { label: "正在投递 · 不可撤回" });
      break;
    }
    case "input.delivered":
    case "input.uncertain":
    case "input.cancelled": {
      if (!messageId) break;
      const state = outcome(e);
      if (state) states.set(messageId, state);
      else states.delete(messageId);
      break;
    }
    case "run.started":
      if (!Array.isArray(d.input_ids)) break;
      for (const input of d.input_ids) {
        const id = messageIds.get(String(input));
        if (id) states.delete(id);
      }
  }
}
