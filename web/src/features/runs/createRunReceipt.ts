import { createEffect, createMemo, createSignal } from "solid-js";
import type { Can } from "../../rpc/can.ts";

/** The receipt of one run over the chat. It closes with its session, with the chat, and when it may not be read any more. */
export function createRunReceipt(deps: {
  ready: () => boolean;
  can: Can;
  activeSessionId: () => string | null;
  view: () => "chat" | "settings";
}) {
  const { ready, can, activeSessionId, view } = deps;
  const [shownReceipt, setShownReceipt] = createSignal<{ sessionId: string; runId: string }>();
  const canReadReceipt = createMemo(() => ready() && can("usage.receipt"));
  createEffect(() => {
    const shown = shownReceipt();
    if (shown && (!canReadReceipt() || shown.sessionId !== activeSessionId() || view() !== "chat"))
      setShownReceipt(undefined);
  });
  return {
    shownReceipt,
    canReadReceipt,
    openReceipt: (sessionId: string, runId: string) => {
      if (canReadReceipt() && sessionId === activeSessionId()) setShownReceipt({ sessionId, runId });
    },
    closeReceipt: () => setShownReceipt(undefined),
  };
}
