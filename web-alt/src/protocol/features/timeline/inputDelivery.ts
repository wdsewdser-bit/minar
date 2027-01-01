import { t } from "../../i18n/translate.ts";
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
  if (d.role === "system_notification") return { label: t("Queued · its turn comes after the tool that runs now") };
  if (d.requested_delivery === "steer")
    return {
      label: t("Interrupt · delivered as soon as the output has stopped, running tools go on in the background"),
    };
  if (d.requested_delivery !== "queue") return undefined;
  return {
    label: t("Queued · delivered after the tool that runs now"),
    ...(d.cancelable_before_dispatch === true ? { cancelInputId: inputId } : {}),
  };
}

/** What became of a message; nothing to say when it arrived in the usual way. */
function outcome(e: DurableEvent): InputDelivery | undefined {
  if (e.type === "input.cancelled")
    return { label: e.data.reason === "user_cancelled_before_delivery" ? INPUT_WITHDRAWN_LABEL : t("Not delivered") };
  if (e.type === "input.uncertain") return { label: t("Delivery unknown · not sent again by itself"), runId: e.run_id };
  return e.data.effective_at === "next_step" ? { label: t("Added to the running turn"), runId: e.run_id } : undefined;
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
      if (id && states.get(id)?.cancelInputId) states.set(id, { label: t("Being delivered · cannot be withdrawn") });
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
